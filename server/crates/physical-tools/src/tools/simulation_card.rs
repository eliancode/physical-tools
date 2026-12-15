//! `show_simulation`: the simulation card. The agent names the run and the file it wrote, says what to show, and gives
//! a verdict; the server converts the file into the card's result format (`physical-sim-results`), stores it as a
//! blob and returns what the viewer (`apps/viewer.html`) draws. The run's question, decision and assumptions come
//! from its record, so the card always says why the run exists.

use super::{ToolDeps, parse_input, viewer_meta};
use crate::{Tool, ToolContext, ToolError, workspace};
use async_trait::async_trait;
use physical_sim_results::{
    self as results, Component, FieldRequest, Plane, Request, SimResult, StreamRequest,
};
use physical_sims::{RunManager, RunState};
use physical_store::BlobStore;
use physical_types::permissions::Capability;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const MAX_TITLE_CHARS: usize = 80;
pub const MAX_REASON_CHARS: usize = 160;
pub const MAX_LABEL_CHARS: usize = 40;
pub const MAX_UNIT_CHARS: usize = 16;
pub const MAX_RESULTS: usize = 4;
pub const MAX_FIELDS: usize = 4;
pub const MAX_SECTIONS: usize = 3;
pub const MAX_CONTEXT: usize = 4;
pub const MAX_LABELS: usize = 5;
pub const MAX_SEEDS: usize = 64;
pub const MAX_STEPS: usize = 200;

/// Largest result file read, in bytes.
pub const MAX_RESULT_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// The default deformation makes the largest displacement this share of the model's size.
const DEFORM_SHARE: f64 = 0.08;

const COMPONENTS: &[&str] = &[
    "auto",
    "magnitude",
    "x",
    "y",
    "z",
    "xx",
    "yy",
    "zz",
    "xy",
    "yz",
    "xz",
    "von_mises",
    "max_principal",
    "min_principal",
];

pub struct ShowSimulation {
    blobs: Arc<dyn BlobStore>,
    runs: RunManager,
}

impl ShowSimulation {
    pub(super) fn new(deps: &ToolDeps) -> Self {
        Self {
            blobs: deps.blobs.clone(),
            runs: deps.sims.runs.clone(),
        }
    }
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
enum View {
    Field,
    Flow,
    Motion,
    Plot,
    Compare,
}

impl View {
    fn as_str(self) -> &'static str {
        match self {
            View::Field => "field",
            View::Flow => "flow",
            View::Motion => "motion",
            View::Plot => "plot",
            View::Compare => "compare",
        }
    }
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
enum Verdict {
    Ok,
    Fails,
    Unclear,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct ResultInput {
    run_id: String,
    path: String,
    label: Option<String>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct FieldInput {
    array: String,
    component: Option<String>,
    label: Option<String>,
    unit: Option<String>,
    factor: Option<f64>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
struct ScaleInput {
    #[serde(default)]
    mode: Option<String>,
    min: Option<f64>,
    max: Option<f64>,
    limit: Option<f64>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct DeformInput {
    array: String,
    scale: Option<f64>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct SectionInput {
    origin: [f64; 3],
    normal: [f64; 3],
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct StreamInput {
    array: String,
    #[serde(default)]
    seeds: Vec<[f64; 3]>,
    max_steps: Option<usize>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct ContextInput {
    path: String,
    label: String,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct LabelInput {
    at: [f64; 3],
    text: String,
}

#[derive(Deserialize, Debug)]
#[serde(untagged)]
enum StepInput {
    Index(usize),
    Name(String),
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Input {
    view: View,
    title: String,
    results: Vec<ResultInput>,
    verdict: Verdict,
    reason: String,
    #[serde(default)]
    fields: Vec<FieldInput>,
    #[serde(default)]
    scale: ScaleInput,
    deform: Option<DeformInput>,
    #[serde(default)]
    sections: Vec<SectionInput>,
    streamlines: Option<StreamInput>,
    surface: Option<bool>,
    #[serde(default)]
    context: Vec<ContextInput>,
    step: Option<StepInput>,
    #[serde(default)]
    animate: bool,
    camera: Option<String>,
    #[serde(default)]
    labels: Vec<LabelInput>,
    max_steps: Option<usize>,
}

fn bad(msg: impl Into<String>) -> ToolError {
    ToolError::InvalidInput(msg.into())
}

/// A short, single-line text: trimmed, not empty, at most `max` characters.
fn short(what: &str, s: &str, max: usize) -> Result<String, ToolError> {
    let t = s.trim();
    if t.is_empty() {
        return Err(bad(format!("`{what}` is empty.")));
    }
    if t.chars().count() > max || t.contains('\n') {
        return Err(bad(format!(
            "`{what}` must be one line of at most {max} characters; it is {}. Say it shorter.",
            t.chars().count()
        )));
    }
    Ok(t.to_string())
}

fn component(s: Option<&str>) -> Result<Component, ToolError> {
    Ok(match s.unwrap_or("auto") {
        "auto" => Component::Auto,
        "magnitude" => Component::Magnitude,
        "x" | "xx" => Component::Index(0),
        "y" | "yy" => Component::Index(1),
        "z" | "zz" => Component::Index(2),
        "xy" => Component::Index(3),
        "yz" => Component::Index(4),
        "xz" => Component::Index(5),
        "von_mises" => Component::VonMises,
        "max_principal" => Component::MaxPrincipal,
        "min_principal" => Component::MinPrincipal,
        other => {
            return Err(bad(format!(
                "`component` `{other}` is not known. Use one of: {}.",
                COMPONENTS.join(", ")
            )));
        }
    })
}

fn finite3(what: &str, v: [f64; 3]) -> Result<[f64; 3], ToolError> {
    if v.iter().all(|x| x.is_finite()) {
        Ok(v)
    } else {
        Err(bad(format!("`{what}` must be three finite numbers.")))
    }
}

/// The validated input: the conversion request (the same for every result) and what the card shows.
struct Plan {
    request: Request,
    display: Value,
    deform_scale: Option<f64>,
}

fn plan(input: &Input) -> Result<Plan, ToolError> {
    let n = input.results.len();
    match input.view {
        View::Compare if !(2..=MAX_RESULTS).contains(&n) => {
            return Err(bad(format!(
                "`compare` shows 2 to {MAX_RESULTS} results side by side; `results` has {n}."
            )));
        }
        View::Compare => {}
        _ if n != 1 => {
            return Err(bad(format!(
                "`{}` shows one result; `results` has {n}. To put variants side by side use `view: compare`.",
                input.view.as_str()
            )));
        }
        _ => {}
    }
    if input.fields.len() > MAX_FIELDS {
        return Err(bad(format!("At most {MAX_FIELDS} `fields`.")));
    }
    if input.sections.len() > MAX_SECTIONS {
        return Err(bad(format!("At most {MAX_SECTIONS} `sections`.")));
    }
    if input.context.len() > MAX_CONTEXT {
        return Err(bad(format!("At most {MAX_CONTEXT} `context` models.")));
    }
    if input.labels.len() > MAX_LABELS {
        return Err(bad(format!(
            "At most {MAX_LABELS} `labels`: mark only what the verdict rests on."
        )));
    }

    let mut req = Request::new(PathBuf::new());
    for f in &input.fields {
        let mut r = FieldRequest::new(f.array.trim());
        if r.array.is_empty() {
            return Err(bad("A field's `array` is empty."));
        }
        r.component = component(f.component.as_deref())?;
        if let Some(l) = &f.label {
            r.label = Some(short("label", l, MAX_LABEL_CHARS)?);
        }
        if let Some(u) = &f.unit {
            r.unit = Some(short("unit", u, MAX_UNIT_CHARS)?);
        }
        if let Some(k) = f.factor {
            if !k.is_finite() || k == 0.0 {
                return Err(bad(
                    "A field's `factor` must be a finite number other than 0.",
                ));
            }
            r.factor = k;
        }
        req.fields.push(r);
    }
    let mut deform_scale = None;
    if let Some(d) = &input.deform {
        if d.array.trim().is_empty() {
            return Err(bad("`deform.array` is empty."));
        }
        req.deform = Some(d.array.trim().to_string());
        if let Some(s) = d.scale {
            if !(s.is_finite() && s > 0.0 && s <= 1e6) {
                return Err(bad("`deform.scale` must be above 0 and at most 1e6."));
            }
            deform_scale = Some(s);
        }
    }
    for s in &input.sections {
        let normal = finite3("sections.normal", s.normal)?;
        if normal.iter().map(|v| v * v).sum::<f64>() < 1e-24 {
            return Err(bad("A section's `normal` must not be zero."));
        }
        req.sections.push(Plane {
            origin: finite3("sections.origin", s.origin)?,
            normal,
        });
    }
    if let Some(s) = &input.streamlines {
        if s.seeds.len() > MAX_SEEDS {
            return Err(bad(format!("At most {MAX_SEEDS} streamline `seeds`.")));
        }
        let seeds = s
            .seeds
            .iter()
            .map(|p| finite3("streamlines.seeds", *p))
            .collect::<Result<_, _>>()?;
        req.streamlines = Some(StreamRequest {
            array: s.array.trim().to_string(),
            seeds,
            max_steps: s.max_steps.unwrap_or(2000).clamp(10, 20_000),
        });
    }
    req.surface = input.surface.unwrap_or(true);
    if let Some(m) = input.max_steps {
        if !(1..=MAX_STEPS).contains(&m) {
            return Err(bad(format!("`max_steps` must be 1 to {MAX_STEPS}.")));
        }
        req.max_steps = m;
    }

    let mode = input
        .scale
        .mode
        .as_deref()
        .unwrap_or(match input.scale.limit {
            Some(_) => "limit",
            None if input.scale.min.is_some() || input.scale.max.is_some() => "fixed",
            None => "auto",
        });
    let num = |v: Option<f64>| v.filter(|x| x.is_finite());
    match mode {
        "auto" => {}
        "fixed" => match (num(input.scale.min), num(input.scale.max)) {
            (Some(a), Some(b)) if a < b => {}
            _ => {
                return Err(bad(
                    "`scale.mode: fixed` needs finite `min` and `max`, with `min` below `max`.",
                ));
            }
        },
        "limit" => {
            if num(input.scale.limit).is_none() {
                return Err(bad(
                    "`scale.mode: limit` needs `limit`: the allowable value, such as the material's allowable \
                     stress divided by the safety factor. Values above it are highlighted.",
                ));
            }
        }
        other => {
            return Err(bad(format!(
                "`scale.mode` `{other}` is not known. Use `auto`, `fixed` or `limit`."
            )));
        }
    }

    let step = match &input.step {
        None => json!("last"),
        Some(StepInput::Index(i)) => json!(i),
        Some(StepInput::Name(s)) if s == "first" || s == "last" => json!(s),
        Some(StepInput::Name(s)) => {
            return Err(bad(format!(
                "`step` `{s}` is not known. Use `first`, `last` or a step number from 0."
            )));
        }
    };
    let camera = input.camera.as_deref().unwrap_or("iso");
    if !["iso", "top", "front", "right"].contains(&camera) {
        return Err(bad(format!(
            "`camera` `{camera}` is not known. Use `iso`, `top`, `front` or `right`."
        )));
    }
    let labels = input
        .labels
        .iter()
        .map(|l| {
            Ok(json!({
                "at": finite3("labels.at", l.at)?,
                "text": short("labels.text", &l.text, MAX_LABEL_CHARS)?,
            }))
        })
        .collect::<Result<Vec<_>, ToolError>>()?;
    let field = req
        .fields
        .first()
        .map(|f| json!(field_name(f)))
        .unwrap_or(Value::Null);
    let display = json!({
        "field": field,
        "scale": {"mode": mode, "min": num(input.scale.min), "max": num(input.scale.max), "limit": num(input.scale.limit)},
        "deform": Value::Null,
        "step": step,
        "animate": input.animate,
        "camera": camera,
        "labels": labels,
    });
    Ok(Plan {
        request: req,
        display,
        deform_scale,
    })
}

/// The key the conversion stores a requested field under, so `display.field` names it.
fn field_name(f: &FieldRequest) -> String {
    let c = match f.component {
        Component::Auto => return f.array.clone(),
        Component::Magnitude => "magnitude".to_string(),
        Component::Index(i) => format!("component {i}"),
        Component::VonMises => "von Mises".to_string(),
        Component::MaxPrincipal => "max principal".to_string(),
        Component::MinPrincipal => "min principal".to_string(),
    };
    format!("{} ({c})", f.array)
}

/// A round number near `x`: 1, 2 or 5 times a power of ten.
fn nice(x: f64) -> f64 {
    if !(x.is_finite() && x > 0.0) {
        return 1.0;
    }
    let p = 10f64.powf(x.log10().floor());
    let m = x / p;
    let m = if m < 1.5 {
        1.0
    } else if m < 3.5 {
        2.0
    } else if m < 7.5 {
        5.0
    } else {
        10.0
    };
    m * p
}

/// A path the agent gave: absolute, or relative to the run's folder. Must resolve inside the allowed folders.
async fn resolve(roots: &[PathBuf], cwd: &Path, path: &str) -> Result<PathBuf, ToolError> {
    let p = Path::new(path.trim());
    let full = if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    };
    let resolved = workspace::resolve_existing(roots, &full.to_string_lossy()).await?;
    let size = tokio::fs::metadata(&resolved)
        .await
        .map_err(|e| ToolError::Failed(format!("Cannot read `{}`: {e}", resolved.display())))?
        .len();
    if size > MAX_RESULT_BYTES {
        return Err(bad(format!(
            "`{}` is {} MB; the card reads at most {} MB. Write fewer steps or a coarser mesh for the picture.",
            resolved.display(),
            size / 1_000_000,
            MAX_RESULT_BYTES / 1_000_000
        )));
    }
    Ok(resolved)
}

#[async_trait]
impl Tool for ShowSimulation {
    fn name(&self) -> &str {
        "show_simulation"
    }

    fn description(&self) -> &str {
        "Show the person a simulation result as a card: once per question, when there is a result worth showing, \
         not after every run. Name the run (`run_id`) and the result file it wrote (`path`: absolute, or relative \
         to the run's folder; .vtu .vtp .vtk .pvd .series .frd, or the JSON result format for motion and plots, \
         or .csv for plots). The card shows the run's question, decision and assumptions; you add the `verdict` \
         (`ok`, `fails`, `unclear`) and one line of `reason`. Views: `field` (stress, displacement, temperature on \
         the part; `deform` for the deformed shape), `flow` (`sections` and `streamlines` through a CFD result), \
         `motion` (bodies and particles over time), `plot` (values over time or a parameter), `compare` (2 to 4 \
         variants side by side, one shared scale). Fields name an array of the file and a `component` (tensors: \
         `von_mises` or a principal stress); `factor` converts units (1e-6 for Pa to MPa). `scale.mode: limit` \
         with the allowable value highlights everything above it. `context` draws the CAD models the part fits \
         around (STL) faintly. At most 5 short `labels`. Unknown arrays fail with the list of arrays the file has."
    }

    fn input_schema(&self) -> Value {
        let p3 =
            json!({"type": "array", "items": {"type": "number"}, "minItems": 3, "maxItems": 3});
        json!({
            "type": "object",
            "required": ["view", "title", "results", "verdict", "reason"],
            "properties": {
                "view": {"type": "string", "enum": ["field", "flow", "motion", "plot", "compare"]},
                "title": {"type": "string", "maxLength": MAX_TITLE_CHARS, "description": "Such as `Bracket, 50 N on the hook`."},
                "results": {
                    "type": "array", "minItems": 1, "maxItems": MAX_RESULTS,
                    "description": "One result; 2 to 4 for `compare`.",
                    "items": {
                        "type": "object", "required": ["run_id", "path"], "additionalProperties": false,
                        "properties": {
                            "run_id": {"type": "string", "description": "The run that wrote the file."},
                            "path": {"type": "string", "description": "The result file: absolute, or relative to the run's folder."},
                            "label": {"type": "string", "maxLength": MAX_LABEL_CHARS, "description": "For `compare`: the variant, such as `3 walls`."}
                        }
                    }
                },
                "verdict": {"type": "string", "enum": ["ok", "fails", "unclear"]},
                "reason": {"type": "string", "maxLength": MAX_REASON_CHARS, "description": "One line: why the verdict, such as `max 18 MPa, allowable 25 MPa`."},
                "fields": {
                    "type": "array", "maxItems": MAX_FIELDS,
                    "description": "The fields to colour by, the first shown first. Omitted: chosen from the file.",
                    "items": {
                        "type": "object", "required": ["array"], "additionalProperties": false,
                        "properties": {
                            "array": {"type": "string", "description": "The array's name in the file."},
                            "component": {"type": "string", "enum": COMPONENTS},
                            "label": {"type": "string", "maxLength": MAX_LABEL_CHARS},
                            "unit": {"type": "string", "maxLength": MAX_UNIT_CHARS, "description": "After `factor`."},
                            "factor": {"type": "number", "description": "Multiplies every value: 1e-6 turns Pa into MPa."}
                        }
                    }
                },
                "scale": {
                    "type": "object", "additionalProperties": false,
                    "properties": {
                        "mode": {"type": "string", "enum": ["auto", "fixed", "limit"]},
                        "min": {"type": "number"}, "max": {"type": "number"},
                        "limit": {"type": "number", "description": "For `limit`: the allowable value, in the field's unit."}
                    }
                },
                "deform": {
                    "type": "object", "required": ["array"], "additionalProperties": false,
                    "properties": {
                        "array": {"type": "string", "description": "The displacement array (3 components)."},
                        "scale": {"type": "number", "exclusiveMinimum": 0, "description": "Omitted: chosen so the deformation is visible."}
                    }
                },
                "sections": {
                    "type": "array", "maxItems": MAX_SECTIONS,
                    "items": {"type": "object", "required": ["origin", "normal"], "additionalProperties": false,
                              "properties": {"origin": p3, "normal": p3}}
                },
                "streamlines": {
                    "type": "object", "required": ["array"], "additionalProperties": false,
                    "properties": {
                        "array": {"type": "string", "description": "The velocity array (3 components)."},
                        "seeds": {"type": "array", "maxItems": MAX_SEEDS, "items": p3, "description": "Start points. Omitted: along the bounding box diagonal."},
                        "max_steps": {"type": "integer", "minimum": 10, "maximum": 20000}
                    }
                },
                "surface": {"type": "boolean", "description": "Draw the part's outer surface (default true)."},
                "context": {
                    "type": "array", "maxItems": MAX_CONTEXT,
                    "description": "STL models drawn faintly around the result, in its coordinates.",
                    "items": {"type": "object", "required": ["path", "label"], "additionalProperties": false,
                              "properties": {"path": {"type": "string", "description": "Absolute path of an STL."},
                                             "label": {"type": "string", "maxLength": MAX_LABEL_CHARS}}}
                },
                "step": {"description": "`first`, `last` (default) or a step number from 0.",
                         "oneOf": [{"type": "string", "enum": ["first", "last"]}, {"type": "integer", "minimum": 0}]},
                "animate": {"type": "boolean"},
                "camera": {"type": "string", "enum": ["iso", "top", "front", "right"]},
                "labels": {
                    "type": "array", "maxItems": MAX_LABELS,
                    "items": {"type": "object", "required": ["at", "text"], "additionalProperties": false,
                              "properties": {"at": p3, "text": {"type": "string", "maxLength": MAX_LABEL_CHARS}}}
                },
                "max_steps": {"type": "integer", "minimum": 1, "maximum": MAX_STEPS, "description": "Most time steps kept (default 60)."}
            },
            "additionalProperties": false
        })
    }

    fn capability(&self) -> Capability {
        Capability::ReadWorkspace
    }

    fn annotations(&self) -> Option<Value> {
        Some(json!({"readOnlyHint": true}))
    }

    fn meta(&self) -> Option<Value> {
        Some(viewer_meta())
    }

    async fn call(&self, ctx: &ToolContext, input: Value) -> Result<Value, ToolError> {
        let input: Input = parse_input(self.name(), input)?;
        let title = short("title", &input.title, MAX_TITLE_CHARS)?;
        let reason = short("reason", &input.reason, MAX_REASON_CHARS)?;
        let Plan {
            request,
            mut display,
            deform_scale,
        } = plan(&input)?;

        let mut context = Vec::new();
        for c in &input.context {
            let path = resolve(&ctx.roots, Path::new("/"), &c.path).await?;
            context.push((short("context.label", &c.label, MAX_LABEL_CHARS)?, path));
        }

        let mut converted: Vec<(Option<String>, SimResult)> = Vec::new();
        let mut purpose = None;
        for r in &input.results {
            let run = self
                .runs
                .get(r.run_id.trim())
                .map_err(|e| super::sims::sim_error(&e))?
                .record;
            if run.state == RunState::Running {
                return Err(bad(format!(
                    "Run `{}` is still running, so its files may be half written. Wait for it with \
                     `simulation_status` and show the result once it has ended.",
                    run.id
                )));
            }
            if purpose.is_none() {
                purpose = run.purpose.clone();
            }
            let path = resolve(&ctx.roots, &run.cwd, &r.path).await?;
            let mut req = request.clone();
            req.path = path;
            req.context = context.clone();
            let state = run.state;
            let id = run.id.clone();
            let mut result = tokio::task::spawn_blocking(move || results::convert(&req))
                .await
                .map_err(|e| ToolError::Failed(format!("the conversion stopped: {e}")))?
                .map_err(|e| bad(format!("{e}")))?;
            if state != RunState::Succeeded {
                result.notes.insert(
                    0,
                    format!(
                        "Run {id} ended `{}`, so this result may be incomplete.",
                        state.as_str()
                    ),
                );
            }
            let label = r
                .label
                .as_deref()
                .map(|l| short("results.label", l, MAX_LABEL_CHARS))
                .transpose()?;
            converted.push((label, result));
        }

        if input.deform.is_some() {
            let scale = deform_scale.unwrap_or_else(|| {
                let max = converted
                    .iter()
                    .map(|(_, r)| r.max_displacement())
                    .fold(0.0, f64::max);
                let size = converted
                    .iter()
                    .map(|(_, r)| r.bbox.or_unit().diagonal())
                    .fold(0.0, f64::max);
                if max > 0.0 {
                    nice((DEFORM_SHARE * size / max).max(1.0))
                } else {
                    1.0
                }
            });
            display["deform"] = json!({"scale": scale});
        }

        let mut variants = Vec::new();
        let mut summaries = Vec::new();
        for (i, (label, result)) in converted.iter().enumerate() {
            let bytes = serde_json::to_vec(result)
                .map_err(|e| ToolError::Failed(format!("cannot store the result: {e}")))?;
            let blob = self
                .blobs
                .put(
                    bytes.into(),
                    Some("simulation-result.json".into()),
                    Some("application/json".into()),
                )
                .await
                .map_err(|e| ToolError::Failed(format!("cannot store the result: {e}")))?;
            let label = label.clone().unwrap_or_else(|| {
                if converted.len() > 1 {
                    format!("variant {}", i + 1)
                } else {
                    title.clone()
                }
            });
            summaries.push(json!({
                "label": label,
                "steps": result.times.len(),
                "fields": result.fields.iter().map(|f| json!({"name": f.name, "unit": f.unit, "range": f.range})).collect::<Vec<_>>(),
                "bodies": result.bodies.len(),
                "particle_sets": result.particles.len(),
                "series": result.series.len(),
                "notes": result.notes,
            }));
            variants.push(json!({
                "label": label,
                "args": {"kind": "simulation", "sha256": blob.sha256},
            }));
        }

        let p = purpose.unwrap_or_default();
        Ok(json!({
            "viewer": {"kind": "simulation", "data_tool": "preview_data", "variants": variants},
            "view": input.view.as_str(),
            "title": title,
            "summary": {
                "question": p.question,
                "decision": p.decision,
                "assumptions": p.assumptions,
                "verdict": match input.verdict { Verdict::Ok => "ok", Verdict::Fails => "fails", Verdict::Unclear => "unclear" },
                "reason": reason,
            },
            "display": display,
            "results": summaries,
        }))
    }
}

#[cfg(test)]
mod tests;
