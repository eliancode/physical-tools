//! From an engine's output file to the card's [`SimResult`]: read the file, pick the steps, build the objects (the
//! outer surface, line cells, section planes, streamlines, context models) and sample the requested fields and the
//! displacement onto them.

use crate::cut::{self, Plane, StreamOptions};
use crate::mesh::{self, Component};
use crate::result::{FieldInfo, Object, Role, SimResult};
use crate::{Array, Dataset, ResultError, frd, native, vtk};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Most numbers a converted result may hold (positions, values, displacements, poses and particles over all steps).
/// Mesh results keep fewer steps to stay below it; other results above it are refused. About 60 MB as JSON.
pub const MAX_NUMBERS: usize = 6_000_000;

/// Most triangles of the outer surface.
pub const MAX_SURFACE_TRIANGLES: usize = 3_000_000;

/// Steps kept by default.
pub const DEFAULT_MAX_STEPS: usize = 60;

/// What to show from one result file.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub path: PathBuf,
    /// The fields to colour by, the first shown first. Empty: up to four arrays chosen automatically.
    pub fields: Vec<FieldRequest>,
    /// The vector array to deform the shape by (a displacement).
    pub deform: Option<String>,
    /// Cuts through the volume.
    pub sections: Vec<Plane>,
    pub streamlines: Option<StreamRequest>,
    /// Draw the outer surface (and line cells). Off shows only sections and streamlines.
    pub surface: bool,
    /// STL files drawn faintly around the result, with their labels.
    pub context: Vec<(String, PathBuf)>,
    /// Most steps to keep; the first and the last are always kept.
    pub max_steps: usize,
}

impl Request {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Request {
            path: path.into(),
            fields: vec![],
            deform: None,
            sections: vec![],
            streamlines: None,
            surface: true,
            context: vec![],
            max_steps: DEFAULT_MAX_STEPS,
        }
    }
}

/// One field to colour by: an array of the file, the scalar to take from it, and how to label it.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldRequest {
    pub array: String,
    pub component: Component,
    pub label: Option<String>,
    pub unit: Option<String>,
    /// Multiplies every value, to change units (1e-6 turns Pa into MPa).
    pub factor: f64,
}

impl FieldRequest {
    pub fn new(array: impl Into<String>) -> Self {
        FieldRequest {
            array: array.into(),
            component: Component::Auto,
            label: None,
            unit: None,
            factor: 1.0,
        }
    }
}

/// Streamlines of a vector array, from seed points.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamRequest {
    pub array: String,
    /// Empty: 24 seeds along the bounding box diagonal.
    pub seeds: Vec<[f64; 3]>,
    pub max_steps: usize,
}

/// The file kinds this crate reads, by extension.
pub const EXTENSIONS: &[&str] = &["vtu", "vtp", "vtk", "pvd", "series", "frd", "json", "csv"];

/// Reads the file and builds what the request asks for.
pub fn convert(req: &Request) -> Result<SimResult, ResultError> {
    let ext = extension(&req.path);
    let mut result = match ext.as_str() {
        "json" => native::read_json(&req.path)?,
        "csv" => native::read_csv(&req.path)?,
        _ => {
            let ds = read_dataset(&req.path)?;
            from_dataset(&ds, req)?
        }
    };
    for (label, path) in &req.context {
        let mut o = native::read_stl(path)?;
        o.name = label.clone();
        o.role = Role::Context;
        result.objects.push(o);
    }
    result.compute_bbox();
    let n = result.number_count();
    if n > MAX_NUMBERS {
        return Err(ResultError::Request(format!(
            "the result holds {n} numbers; the card takes at most {MAX_NUMBERS}. Write fewer steps, fewer \
             particles or a coarser mesh for the picture"
        )));
    }
    Ok(result)
}

/// The lowercase extension, with `.vtm.series` and the like counted as `series`.
fn extension(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// Reads a mesh result file of any supported kind.
pub fn read_dataset(path: &Path) -> Result<Dataset, ResultError> {
    match extension(path).as_str() {
        "vtu" | "vtp" => vtk::read_xml(path),
        "vtk" => vtk::read_legacy(path),
        "pvd" => vtk::read_pvd(path),
        "series" => vtk::read_series(path),
        "frd" => frd::read_frd(path),
        other => Err(ResultError::format(
            path,
            format!(
                "{} is not a result format the card reads. It reads {}; convert other formats to .vtu with the \
                 meshio simulator",
                if other.is_empty() {
                    "a file without an extension".to_string()
                } else {
                    format!("`.{other}`")
                },
                EXTENSIONS
                    .iter()
                    .map(|e| format!(".{e}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )),
    }
}

/// How an object's vertices take values from the dataset's points.
enum Sampler {
    /// Vertex `i` is dataset point `ids[i]`.
    Points(Vec<u32>),
    /// Vertex `i` lies between two points.
    Edges(Vec<(u32, u32, f64)>),
    /// Vertex `i` is a weighted mix of points.
    Weights(Vec<Vec<(u32, f64)>>),
}

impl Sampler {
    fn sample(&self, full: &[f64]) -> Vec<f32> {
        let at = |i: u32| full.get(i as usize).copied().unwrap_or(f64::NAN);
        match self {
            Sampler::Points(ids) => ids.iter().map(|&i| at(i) as f32).collect(),
            Sampler::Edges(e) => e
                .iter()
                .map(|&(a, b, t)| ((1.0 - t) * at(a) + t * at(b)) as f32)
                .collect(),
            Sampler::Weights(w) => w
                .iter()
                .map(|ws| ws.iter().map(|&(i, k)| k * at(i)).sum::<f64>() as f32)
                .collect(),
        }
    }

    fn sample_vectors(&self, full: &[[f64; 3]]) -> Vec<f32> {
        let mut out = Vec::new();
        for c in 0..3 {
            let comp: Vec<f64> = full.iter().map(|v| v[c]).collect();
            out.push(self.sample(&comp));
        }
        (0..out[0].len())
            .flat_map(|i| [out[0][i], out[1][i], out[2][i]])
            .collect()
    }
}

/// Builds the result of a mesh dataset.
pub fn from_dataset(ds: &Dataset, req: &Request) -> Result<SimResult, ResultError> {
    let mut r = SimResult::new();
    let mut objects: Vec<(Object, Sampler)> = Vec::new();
    let empty = || Object {
        name: String::new(),
        role: Role::Part,
        positions: vec![],
        triangles: vec![],
        strips: vec![],
        values: BTreeMap::new(),
        displacement: vec![],
    };

    if req.surface {
        let surface = mesh::boundary_surface(ds);
        if surface.triangles.len() > MAX_SURFACE_TRIANGLES {
            return Err(ResultError::Request(format!(
                "the outer surface has {} triangles; the card draws at most {MAX_SURFACE_TRIANGLES}. Use a coarser \
                 mesh for the picture, or show sections only (`surface: false`)",
                surface.triangles.len()
            )));
        }
        if !surface.triangles.is_empty() {
            let (ids, local) = compact(surface.triangles.iter().flatten().copied());
            let mut o = empty();
            o.name = "part".into();
            o.positions = positions(ds, &ids);
            o.triangles = surface
                .triangles
                .iter()
                .flatten()
                .map(|p| local[p])
                .collect();
            objects.push((o, Sampler::Points(ids)));
        }
        let strips = mesh::line_strips(ds);
        if !strips.is_empty() {
            let (ids, local) = compact(strips.iter().flatten().copied());
            let mut o = empty();
            o.name = "lines".into();
            o.role = Role::Lines;
            o.positions = positions(ds, &ids);
            let mut flat = Vec::new();
            for s in &strips {
                o.strips.push(flat.len() as u32);
                flat.extend(s.iter().map(|p| local[p]));
            }
            o.strips.push(flat.len() as u32);
            // Line vertices are listed per strip, so a point shared by two strips appears twice.
            let ids_per_vertex: Vec<u32> = flat.iter().map(|&l| ids[l as usize]).collect();
            o.positions = positions(ds, &ids_per_vertex);
            objects.push((o, Sampler::Points(ids_per_vertex)));
        }
    }

    for (i, plane) in req.sections.iter().enumerate() {
        let s = cut::plane_section(ds, *plane);
        if s.triangles.is_empty() {
            r.notes
                .push(format!("Section {} does not cut the mesh.", i + 1));
            continue;
        }
        if s.skipped_cells > 0 {
            r.notes.push(format!(
                "Section {} leaves out {} polyhedral cells, so it may have holes.",
                i + 1,
                s.skipped_cells
            ));
        }
        let mut o = empty();
        o.name = format!("section {}", i + 1);
        o.role = Role::Section;
        o.positions = s.positions.iter().flatten().map(|&v| v as f32).collect();
        o.triangles = s.triangles.iter().flatten().copied().collect();
        objects.push((o, Sampler::Edges(s.interp)));
    }

    let steps_all = ds.steps.len();
    let fields = if req.fields.is_empty() {
        auto_fields(ds)
    } else {
        req.fields.clone()
    };
    let field_keys: Vec<(String, FieldRequest)> =
        fields.into_iter().map(|f| (field_key(&f), f)).collect();

    if let Some(sr) = &req.streamlines {
        let last = steps_all - 1;
        let v = point_vectors(ds, last, &sr.array)?;
        let seeds = if sr.seeds.is_empty() {
            let b = bbox(ds);
            let at = |t: f64| [0, 1, 2].map(|k| b.0[k] + t * (b.1[k] - b.0[k]));
            cut::seeds_on_line(at(0.05), at(0.95), 24)
        } else {
            sr.seeds.clone()
        };
        let lines = cut::streamlines(
            ds,
            &v,
            &StreamOptions {
                seeds,
                max_steps: sr.max_steps.max(10),
                step_fraction: 0.3,
                both_directions: true,
            },
        );
        if lines.is_empty() {
            r.notes.push(
                "No streamline could be traced: the seeds are outside the mesh or the flow is zero there.".into(),
            );
        } else {
            let mut o = empty();
            o.name = "streamlines".into();
            o.role = Role::Streamlines;
            let mut weights = Vec::new();
            for l in &lines {
                o.strips.push((o.positions.len() / 3) as u32);
                o.positions
                    .extend(l.points.iter().flatten().map(|&v| v as f32));
                weights.extend(l.weights.iter().cloned());
            }
            o.strips.push((o.positions.len() / 3) as u32);
            if steps_all > 1 {
                r.notes.push(format!(
                    "Streamlines follow `{}` at the last step.",
                    sr.array
                ));
            }
            objects.push((o, Sampler::Weights(weights)));
        }
    }

    // Keep as many steps as the size budget allows.
    let vertices: usize = objects.iter().map(|(o, _)| o.vertex_count()).sum();
    let per_step = vertices * (field_keys.len() + if req.deform.is_some() { 3 } else { 0 });
    let budget = MAX_NUMBERS.saturating_sub(vertices * 3) / per_step.max(1);
    let keep = req.max_steps.max(1).min(budget.max(1));
    let chosen = pick_steps(steps_all, keep);
    if chosen.len() < steps_all {
        r.notes.push(format!(
            "Showing {} of {} steps, evenly spaced, with the first and the last.",
            chosen.len(),
            steps_all
        ));
    }
    r.times = chosen.iter().map(|&s| ds.steps[s].time).collect();

    for (key, f) in &field_keys {
        let mut found = false;
        for &s in &chosen {
            let full = match point_scalar(ds, s, f)? {
                Some(v) => {
                    found = true;
                    v
                }
                None => vec![f64::NAN; ds.points.len()],
            };
            for (o, sampler) in objects.iter_mut() {
                o.values
                    .entry(key.clone())
                    .or_default()
                    .push(sampler.sample(&full));
            }
        }
        if !found {
            return Err(ResultError::Request(format!(
                "the result has no array `{}`. It has: {}",
                f.array,
                ds.array_names().join(", ")
            )));
        }
        r.fields.push(FieldInfo {
            name: key.clone(),
            label: f.label.clone().unwrap_or_else(|| key.clone()),
            unit: f.unit.clone().unwrap_or_default(),
            range: [0.0, 0.0],
            step_ranges: vec![],
        });
    }

    if let Some(name) = &req.deform {
        for &s in &chosen {
            let v = point_vectors(ds, s, name)?;
            for (o, sampler) in objects.iter_mut() {
                o.displacement.push(sampler.sample_vectors(&v));
            }
        }
    }

    r.objects = objects.into_iter().map(|(o, _)| o).collect();
    if r.objects.is_empty() {
        return Err(ResultError::Request(
            "nothing to draw: the mesh has no surface, no line cells, and no section or streamline was made".into(),
        ));
    }
    r.compute_ranges();
    r.compute_bbox();
    Ok(r)
}

/// Unique point ids in first-use order, and each one's index among them.
fn compact(ids: impl Iterator<Item = u32>) -> (Vec<u32>, std::collections::HashMap<u32, u32>) {
    let mut order = Vec::new();
    let mut local = std::collections::HashMap::new();
    for id in ids {
        local.entry(id).or_insert_with(|| {
            order.push(id);
            (order.len() - 1) as u32
        });
    }
    (order, local)
}

fn positions(ds: &Dataset, ids: &[u32]) -> Vec<f32> {
    ids.iter()
        .flat_map(|&i| ds.points[i as usize].map(|v| v as f32))
        .collect()
}

fn bbox(ds: &Dataset) -> ([f64; 3], [f64; 3]) {
    let mut lo = [f64::INFINITY; 3];
    let mut hi = [f64::NEG_INFINITY; 3];
    for p in &ds.points {
        for k in 0..3 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    (lo, hi)
}

/// `count` step indices out of `total`, evenly spaced, with the first and the last.
pub fn pick_steps(total: usize, count: usize) -> Vec<usize> {
    if total <= count {
        return (0..total).collect();
    }
    if count <= 1 {
        return vec![total - 1];
    }
    let mut out: Vec<usize> = (0..count)
        .map(|i| ((i as f64) * (total - 1) as f64 / (count - 1) as f64).round() as usize)
        .collect();
    out.dedup();
    out
}

/// The key a field is stored under: the array name, plus the component when it is not the array's own scalar.
fn field_key(f: &FieldRequest) -> String {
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

/// Up to four arrays of the first step that make sense as colours, points first. Id arrays are left out.
fn auto_fields(ds: &Dataset) -> Vec<FieldRequest> {
    let Some(step) = ds.steps.first() else {
        return vec![];
    };
    let mut seen = std::collections::HashSet::new();
    step.point_data
        .iter()
        .chain(&step.cell_data)
        .filter(|a| matches!(a.components, 1 | 3 | 6 | 9))
        .filter(|a| {
            let n = a.name.to_lowercase();
            !(n.ends_with("ids") || n.ends_with("_id") || n.starts_with("vtk") || n == "id")
        })
        .filter(|a| seen.insert(a.name.clone()))
        .take(4)
        .map(|a| {
            let mut f = FieldRequest::new(&a.name);
            let label = match a.components {
                3 => format!("{} (magnitude)", a.name),
                6 | 9 => format!("{} (von Mises)", a.name),
                _ => a.name.clone(),
            };
            f.label = Some(label);
            f
        })
        .collect()
}

/// The array `name` of step `step`: a point array, or a cell array (second). Exact names first, then any case.
fn find<'a>(ds: &'a Dataset, step: usize, name: &str) -> Option<(&'a Array, bool)> {
    let s = ds.steps.get(step)?;
    let exact = |list: &'a [Array]| list.iter().find(|a| a.name == name);
    let loose = |list: &'a [Array]| list.iter().find(|a| a.name.eq_ignore_ascii_case(name));
    exact(&s.point_data)
        .map(|a| (a, false))
        .or_else(|| exact(&s.cell_data).map(|a| (a, true)))
        .or_else(|| loose(&s.point_data).map(|a| (a, false)))
        .or_else(|| loose(&s.cell_data).map(|a| (a, true)))
}

/// The field's scalar at every dataset point in `step`, cell values averaged to points. `None` when this step lacks
/// the array.
fn point_scalar(
    ds: &Dataset,
    step: usize,
    f: &FieldRequest,
) -> Result<Option<Vec<f64>>, ResultError> {
    let Some((a, is_cell)) = find(ds, step, &f.array) else {
        return Ok(None);
    };
    let a: Cow<Array> = if is_cell {
        Cow::Owned(mesh::cell_to_point(ds, a))
    } else {
        Cow::Borrowed(a)
    };
    let mut v = mesh::scalar(&a, f.component)?;
    if f.factor != 1.0 {
        v.iter_mut().for_each(|x| *x *= f.factor);
    }
    Ok(Some(v))
}

/// A 3-component array at every dataset point in `step`.
fn point_vectors(ds: &Dataset, step: usize, name: &str) -> Result<Vec<[f64; 3]>, ResultError> {
    let (a, is_cell) = find(ds, step, name).ok_or_else(|| {
        ResultError::Request(format!(
            "the result has no array `{name}`. It has: {}",
            ds.array_names().join(", ")
        ))
    })?;
    if a.components != 3 {
        return Err(ResultError::Request(format!(
            "`{name}` has {} components; a displacement or velocity needs 3",
            a.components
        )));
    }
    let a: Cow<Array> = if is_cell {
        Cow::Owned(mesh::cell_to_point(ds, a))
    } else {
        Cow::Borrowed(a)
    };
    Ok((0..a.len())
        .map(|i| {
            let t = a.tuple(i);
            [t[0], t[1], t[2]]
        })
        .collect())
}

impl SimResult {
    /// How many numbers the bulk arrays hold, which is what the card has to fetch.
    pub fn number_count(&self) -> usize {
        let objects: usize = self
            .objects
            .iter()
            .map(|o| {
                o.positions.len()
                    + o.triangles.len()
                    + o.strips.len()
                    + o.values.values().flatten().map(Vec::len).sum::<usize>()
                    + o.displacement.iter().map(Vec::len).sum::<usize>()
            })
            .sum();
        let bodies: usize = self.bodies.iter().map(|b| b.poses.len()).sum();
        let particles: usize = self
            .particles
            .iter()
            .flat_map(|p| &p.positions)
            .map(Vec::len)
            .sum();
        let series: usize = self.series.iter().map(|s| s.x.len() * 2).sum();
        objects + bodies + particles + series
    }

    /// The largest displacement length on any object and step, for choosing a deformation scale.
    pub fn max_displacement(&self) -> f64 {
        self.objects
            .iter()
            .flat_map(|o| &o.displacement)
            .flat_map(|d| d.as_chunks::<3>().0.iter())
            .map(|v| ((v[0] * v[0] + v[1] * v[1] + v[2] * v[2]) as f64).sqrt())
            .filter(|v| v.is_finite())
            .fold(0.0, f64::max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Step, cell};

    /// Two unit hexes along x, with a temperature, a displacement and a stress per point, over 3 steps.
    fn bar() -> Dataset {
        let mut points = Vec::new();
        for x in 0..3 {
            for (y, z) in [(0, 0), (1, 0), (1, 1), (0, 1)] {
                points.push([x as f64, y as f64, z as f64]);
            }
        }
        // Hex corners: bottom (z=0) 0-3 counter-clockwise, top above them.
        let hex = |x: u32| {
            let a = x * 4;
            let b = a + 4;
            vec![a, b, b + 1, a + 1, a + 3, b + 3, b + 2, a + 2]
        };
        let steps = (0..3)
            .map(|s| {
                let s = s as f64;
                let n = points.len();
                Step {
                    time: s * 0.5,
                    point_data: vec![
                        Array::new("T", 1, points.iter().map(|p| p[0] * 10.0 + s).collect()),
                        Array::new(
                            "DISP",
                            3,
                            points
                                .iter()
                                .flat_map(|p| [0.0, 0.0, -0.01 * p[0] * s])
                                .collect(),
                        ),
                        Array::new(
                            "S",
                            6,
                            (0..n).flat_map(|_| [s, 0.0, 0.0, 0.0, 0.0, 0.0]).collect(),
                        ),
                    ],
                    cell_data: vec![Array::new("rho", 1, vec![1.0, 3.0])],
                }
            })
            .collect();
        let ds = Dataset {
            points,
            cell_types: vec![cell::HEXAHEDRON; 2],
            cell_offsets: vec![0, 8, 16],
            connectivity: [hex(0), hex(1)].concat(),
            polyhedra: Default::default(),
            steps,
        };
        ds.validate().unwrap();
        ds
    }

    #[test]
    fn fields_and_displacement_are_sampled_on_the_surface_for_every_step() {
        let ds = bar();
        let mut req = Request::new("bar.vtu");
        let mut s = FieldRequest::new("S");
        s.component = Component::VonMises;
        s.unit = Some("MPa".into());
        req.fields = vec![FieldRequest::new("T"), s];
        req.deform = Some("DISP".into());
        let r = from_dataset(&ds, &req).unwrap();
        assert_eq!(r.times, vec![0.0, 0.5, 1.0]);
        let part = &r.objects[0];
        assert_eq!(part.role, Role::Part);
        assert_eq!(part.triangles.len() / 3, 20, "10 outer quads of two hexes");
        assert_eq!(part.vertex_count(), 12);
        assert_eq!(part.values["T"].len(), 3);
        assert_eq!(r.fields[1].name, "S (von Mises)");
        assert_eq!(r.fields[1].unit, "MPa");
        assert_eq!(r.fields[1].step_ranges[2], [2.0, 2.0]);
        assert_eq!(r.fields[0].range, [0.0, 22.0]);
        assert_eq!(part.displacement.len(), 3);
        assert!((r.max_displacement() - 0.04).abs() < 1e-6);
    }

    #[test]
    fn cell_values_are_averaged_to_points_and_unknown_arrays_name_what_exists() {
        let ds = bar();
        let mut req = Request::new("bar.vtu");
        req.fields = vec![FieldRequest::new("RHO")];
        let r = from_dataset(&ds, &req).unwrap();
        assert_eq!(r.fields[0].range, [1.0, 3.0]);
        req.fields = vec![FieldRequest::new("pressure")];
        let err = from_dataset(&ds, &req).unwrap_err().to_string();
        assert!(
            err.contains("no array `pressure`") && err.contains("T (1)"),
            "{err}"
        );
    }

    #[test]
    fn sections_interpolate_and_a_plane_outside_is_a_note() {
        let ds = bar();
        let mut req = Request::new("bar.vtu");
        req.fields = vec![FieldRequest::new("T")];
        req.surface = false;
        req.sections = vec![
            Plane {
                origin: [0.5, 0.0, 0.0],
                normal: [1.0, 0.0, 0.0],
            },
            Plane {
                origin: [9.0, 0.0, 0.0],
                normal: [1.0, 0.0, 0.0],
            },
        ];
        let r = from_dataset(&ds, &req).unwrap();
        assert_eq!(r.objects.len(), 1);
        assert_eq!(r.objects[0].role, Role::Section);
        for v in &r.objects[0].values["T"][0] {
            assert!((v - 5.0).abs() < 1e-5, "T at x=0.5 is 5 at step 0, got {v}");
        }
        assert!(r.notes.iter().any(|n| n.contains("Section 2 does not cut")));
    }

    #[test]
    fn streamlines_follow_a_vector_field() {
        let mut ds = bar();
        for s in &mut ds.steps {
            s.point_data.push(Array::new(
                "U",
                3,
                ds.points.iter().flat_map(|_| [1.0, 0.0, 0.0]).collect(),
            ));
        }
        let mut req = Request::new("bar.vtu");
        req.surface = false;
        req.fields = vec![FieldRequest::new("T")];
        req.streamlines = Some(StreamRequest {
            array: "U".into(),
            seeds: vec![[0.1, 0.5, 0.5]],
            max_steps: 500,
        });
        let r = from_dataset(&ds, &req).unwrap();
        let o = &r.objects[0];
        assert_eq!(o.role, Role::Streamlines);
        assert_eq!(o.strips.len(), 2);
        let xs: Vec<f32> = o.positions.chunks(3).map(|p| p[0]).collect();
        // The trace stops within one step of the wall.
        assert!(
            *xs.first().unwrap() <= 0.11 && *xs.last().unwrap() > 1.6,
            "{xs:?}"
        );
        assert!(xs.windows(2).all(|w| w[1] > w[0]), "{xs:?}");
    }

    #[test]
    fn steps_are_thinned_evenly_keeping_both_ends() {
        assert_eq!(pick_steps(5, 10), vec![0, 1, 2, 3, 4]);
        assert_eq!(pick_steps(101, 3), vec![0, 50, 100]);
        assert_eq!(pick_steps(10, 1), vec![9]);
        let ds = bar();
        let mut req = Request::new("bar.vtu");
        req.max_steps = 2;
        let r = from_dataset(&ds, &req).unwrap();
        assert_eq!(r.times, vec![0.0, 1.0]);
        assert!(r.notes.iter().any(|n| n.contains("2 of 3 steps")));
    }

    #[test]
    fn automatic_fields_skip_ids_and_label_vectors_and_tensors() {
        let mut ds = bar();
        ds.steps[0]
            .point_data
            .push(Array::new("vtkOriginalPointIds", 1, vec![0.0; 12]));
        let r = from_dataset(&ds, &Request::new("bar.vtu")).unwrap();
        let labels: Vec<&str> = r.fields.iter().map(|f| f.label.as_str()).collect();
        assert_eq!(labels, ["T", "DISP (magnitude)", "S (von Mises)", "rho"]);
    }

    #[test]
    fn unknown_extensions_say_which_ones_are_read() {
        let err = read_dataset(Path::new("/x/result.xdmf"))
            .unwrap_err()
            .to_string();
        assert!(err.contains(".vtu") && err.contains("meshio"), "{err}");
    }
}
