//! `record_observation` and `recall_observations`: the memory of the physical world (see [`crate::world`]).
//!
//! Open in every mode and never ask the person: they only add to and read a file of the server's own. An agent names
//! its project by folder; the folder is resolved like any other path, so the same project always gets the same key.

use super::{ToolDeps, failed, parse_input};
use crate::queue::local_time;
use crate::workspace::resolve_existing;
use crate::world::{Observation, ObservationKind, ObservedBy, WorldLog};
use crate::{OutcomeRecord, PrintLog, PrintLogEntry, Tool, ToolContext, ToolError};
use async_trait::async_trait;
use physical_types::PrintRequestId;
use physical_types::permissions::Capability;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

/// One fact per observation: long enough for a sentence or three, short enough to scan a list of them.
const MAX_TEXT_CHARS: usize = 500;
const MAX_NAME_CHARS: usize = 100;
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;

const KINDS: [&str; 6] = [
    "print", "object", "printer", "filament", "workshop", "other",
];

/// The project's folder as a stable key: canonical, inside the server's roots, and a folder.
async fn project_key(ctx: &ToolContext, project: &str) -> Result<String, ToolError> {
    let path = resolve_existing(&ctx.roots, project.trim()).await?;
    if !path.is_dir() {
        return Err(ToolError::InvalidInput(format!(
            "`project` must be your project's folder, and `{}` is a file. Pass the folder, e.g. the repository's \
             root.",
            path.display()
        )));
    }
    Ok(path.to_string_lossy().into_owned())
}

fn trimmed(field: &str, text: &str, max: usize) -> Result<String, ToolError> {
    let text = text.trim();
    let len = text.chars().count();
    if len > max {
        return Err(ToolError::InvalidInput(format!(
            "`{field}` is {len} characters; the limit is {max}. Record one fact per observation: split it up or \
             shorten it, and call the tool again."
        )));
    }
    Ok(text.to_string())
}

pub struct RecordObservation {
    world: Arc<WorldLog>,
    print_log: Option<Arc<PrintLog>>,
}

impl RecordObservation {
    pub(super) fn new(deps: &ToolDeps) -> Self {
        Self {
            world: deps.world.clone(),
            print_log: deps.print_log.clone(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordInput {
    kind: ObservationKind,
    text: String,
    project: Option<String>,
    print_request_id: Option<String>,
    thread_id: Option<String>,
}

#[async_trait]
impl Tool for RecordObservation {
    fn name(&self) -> &str {
        "record_observation"
    }

    fn description(&self) -> &str {
        "Add one fact about the physical world to the memory every agent thread on this machine shares: how a \
         print turned out (from the person or a photo, never assumed), a physical object that now exists and \
         where it is, a measured size, how the printer or a filament behaves, the workshop. Record it as soon as \
         you learn it, without asking the person; one call per fact. With `project` it belongs to that project; \
         without, to the whole machine (printers, filament, the room). The server already records each print \
         that ends, so add what it cannot see: the result. When the person says how a print turned out, record it with \
         that print's `print_request_id`."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["kind", "text"],
            "properties": {
                "kind": {"type": "string", "enum": KINDS, "description": "`print`: how a print turned out. `object`: a physical thing, where it is, its real sizes. `printer`: how a printer behaves. `filament`: how a material behaves. `workshop`: the room and the setup. `other`."},
                "text": {"type": "string", "description": "The fact, at most 500 characters, plain and specific: what, how much, who said so. E.g. \"Hook v3 (preq_…) printed fine; the 6 mm hole is 0.3 mm tight, the person drilled it out.\""},
                "project": {"type": "string", "description": "Optional: the absolute path of your project's folder, when the fact is about this project. Leave it out for facts about the printers, filament or workshop that every project should know."},
                "print_request_id": {"type": "string", "description": "Optional: the print request it is about."},
                "thread_id": {"type": "string", "description": "Optional: your thread id (`echo $T3CODE_THREAD_ID`)."}
            },
            "additionalProperties": false
        })
    }

    fn capability(&self) -> Capability {
        Capability::Memory
    }

    fn annotations(&self) -> Option<Value> {
        Some(json!({"destructiveHint": false, "readOnlyHint": false}))
    }

    async fn call(&self, ctx: &ToolContext, input: Value) -> Result<Value, ToolError> {
        let input: RecordInput = parse_input(self.name(), input)?;
        let text = trimmed("text", &input.text, MAX_TEXT_CHARS)?;
        if text.is_empty() {
            return Err(ToolError::InvalidInput("`text` must not be empty.".into()));
        }
        let optional = |field: &str, v: Option<String>| -> Result<Option<String>, ToolError> {
            let v = trimmed(field, v.as_deref().unwrap_or_default(), MAX_NAME_CHARS)?;
            Ok(Some(v).filter(|v| !v.is_empty()))
        };
        let print_request_id = optional("print_request_id", input.print_request_id)?;
        if let Some(id) = &print_request_id
            && !id.starts_with(&format!("{}_", PrintRequestId::PREFIX))
        {
            return Err(ToolError::InvalidInput(format!(
                "`print_request_id` `{id}` is not a print request id; they start with `{}_`.",
                PrintRequestId::PREFIX
            )));
        }
        let project = match input.project.as_deref().map(str::trim) {
            Some(p) if !p.is_empty() => Some(project_key(ctx, p).await?),
            _ => None,
        };
        let mut obs = Observation::new(ObservedBy::Agent, input.kind, text);
        obs.project = project;
        obs.print_request_id = print_request_id.map(PrintRequestId);
        obs.thread_id = optional("thread_id", input.thread_id)?;
        self.world
            .append(&obs)
            .await
            .map_err(|e| failed("Saving the observation", e))?;
        // The observation is saved; a print log that cannot be written must not make the call look failed, or the
        // agent records the same fact again.
        let mut warning = None;
        if let (Some(log), Some(request_id)) = (&self.print_log, &obs.print_request_id) {
            let line = OutcomeRecord::new(request_id.to_string(), obs.text.clone(), obs.at);
            if let Err(e) = log.append(&PrintLogEntry::Outcome(line)).await {
                tracing::warn!("print log: {e}");
                warning = Some(format!(
                    "The observation is saved, but the print log could not be written: {e}. Do not record it \
                     again; tell the person, who can check the server's data folder."
                ));
            }
        }
        let scope = match &obs.project {
            Some(p) => format!("the project at {p}"),
            None => "the whole machine".into(),
        };
        let mut out = json!({"ok": true, "observation_id": obs.id, "scope": scope});
        if let Some(w) = warning {
            out["warning"] = json!(w);
        }
        Ok(out)
    }
}

pub struct RecallObservations {
    world: Arc<WorldLog>,
}

impl RecallObservations {
    pub(super) fn new(deps: &ToolDeps) -> Self {
        Self {
            world: deps.world.clone(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecallInput {
    project: Option<String>,
    kind: Option<ObservationKind>,
    query: Option<String>,
    limit: Option<usize>,
}

#[async_trait]
impl Tool for RecallObservations {
    fn name(&self) -> &str {
        "recall_observations"
    }

    fn description(&self) -> &str {
        "Read the shared memory of the physical world, newest first: what has been printed and how it turned \
         out, objects that exist, how the printers and filaments behave. Call it before designing or printing, \
         with your project's folder: you get that project's observations and the machine-wide ones. Without \
         `project` you get every project's. Narrow it with `kind` or `query` (words that must all appear)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "project": {"type": "string", "description": "Optional: the absolute path of your project's folder. Returns its observations and the machine-wide ones."},
                "kind": {"type": "string", "enum": KINDS, "description": "Optional: only this kind."},
                "query": {"type": "string", "description": "Optional: words that must all appear in the text, any case, e.g. \"hook petg\"."},
                "limit": {"type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "description": "Optional: how many of the newest matches to return; default 50."}
            },
            "additionalProperties": false
        })
    }

    fn capability(&self) -> Capability {
        Capability::Memory
    }

    fn annotations(&self) -> Option<Value> {
        Some(json!({"readOnlyHint": true}))
    }

    async fn call(&self, ctx: &ToolContext, input: Value) -> Result<Value, ToolError> {
        let input: RecallInput = parse_input(self.name(), input)?;
        let project = match input.project.as_deref().map(str::trim) {
            Some(p) if !p.is_empty() => Some(project_key(ctx, p).await?),
            _ => None,
        };
        let words: Vec<String> = input
            .query
            .as_deref()
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        let limit = input.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
        let all = self
            .world
            .read()
            .await
            .map_err(|e| failed("Reading the observations", e))?;
        let matching: Vec<&Observation> = all
            .iter()
            .rev()
            .filter(|o| match (&project, &o.project) {
                (Some(want), Some(have)) => want == have,
                _ => true,
            })
            .filter(|o| input.kind.is_none_or(|k| k == o.kind))
            .filter(|o| {
                let text = o.text.to_lowercase();
                words.iter().all(|w| text.contains(w))
            })
            .collect();
        let shown: Vec<Value> = matching
            .iter()
            .take(limit)
            .map(|o| {
                let mut v = json!({
                    "id": o.id,
                    "at": local_time(o.at),
                    "kind": o.kind,
                    "by": o.by,
                    "text": o.text,
                    "scope": if o.project.is_some() { "project" } else { "machine" },
                });
                if project.is_none()
                    && let Some(p) = &o.project
                {
                    v["project"] = json!(p);
                }
                if let Some(id) = &o.print_request_id {
                    v["print_request_id"] = json!(id);
                }
                v
            })
            .collect();
        Ok(json!({"matching": matching.len(), "observations": shown}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::*;
    use physical_types::permissions::PermissionMode;

    #[tokio::test]
    async fn observations_are_shared_per_project_and_machine_wide() {
        let f = Fixture::new();
        let r = f.registry();
        let ctx = f.ctx(PermissionMode::Ask);
        let other = f.workspace.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let here = f.workspace.to_string_lossy().into_owned();

        for (kind, text, project) in [
            ("printer", "The bed runs 5 C cold.", None),
            (
                "print",
                " Hook v1 came out fine. ",
                Some(format!("{here}/")),
            ),
            (
                "object",
                "Shelf bracket sits in the hall.",
                Some(other.to_string_lossy().into_owned()),
            ),
        ] {
            let mut input = json!({"kind": kind, "text": text});
            if let Some(p) = project {
                input["project"] = json!(p);
            }
            r.invoke(&ctx, "record_observation", input).await.unwrap();
        }

        let mine = r
            .invoke(&ctx, "recall_observations", json!({"project": here}))
            .await
            .unwrap();
        assert_eq!(mine["matching"], 2);
        assert_eq!(mine["observations"][0]["text"], "Hook v1 came out fine.");
        assert_eq!(mine["observations"][0]["scope"], "project");
        assert!(mine["observations"][0].get("project").is_none());
        assert_eq!(mine["observations"][1]["scope"], "machine");
        assert_eq!(mine["observations"][1]["by"], "agent");

        let everything = r
            .invoke(&ctx, "recall_observations", json!({}))
            .await
            .unwrap();
        assert_eq!(everything["matching"], 3);
        assert!(
            everything["observations"][0]["project"]
                .as_str()
                .unwrap()
                .ends_with("/other")
        );

        let found = r
            .invoke(
                &ctx,
                "recall_observations",
                json!({"query": "BED  cold", "kind": "printer", "limit": 1}),
            )
            .await
            .unwrap();
        assert_eq!(found["matching"], 1);
        assert_eq!(found["observations"][0]["kind"], "printer");
    }

    #[tokio::test]
    async fn bad_observations_are_refused_and_not_written() {
        let f = Fixture::new();
        let tool = RecordObservation::new(&f.deps());
        let ctx = f.ctx(PermissionMode::Plan);
        for bad in [
            json!({"kind": "print", "text": "   "}),
            json!({"kind": "print", "text": "x".repeat(501)}),
            json!({"kind": "weather", "text": "x"}),
            json!({"kind": "print", "text": "x", "project": "relative/path"}),
            json!({"kind": "print", "text": "x", "project": "/"}),
            json!({"kind": "print", "text": "x", "project": f.workspace.join("part.stl")}),
            json!({"kind": "print", "text": "x", "print_request_id": "abc"}),
        ] {
            assert!(
                matches!(
                    tool.call(&ctx, bad.clone()).await,
                    Err(ToolError::InvalidInput(_))
                ),
                "{bad}"
            );
        }
        assert!(!f.observations_file().exists());
    }

    #[tokio::test]
    async fn an_outcome_for_a_print_goes_to_the_print_log_when_it_is_on() {
        let f = Fixture::new();
        let r = f.registry();
        let ctx = f.ctx(PermissionMode::Ask);
        let id = physical_types::PrintRequestId::new().to_string();
        r.invoke(
            &ctx,
            "record_observation",
            json!({"kind": "print", "text": "Hook fits the drawer.", "print_request_id": id}),
        )
        .await
        .unwrap();
        r.invoke(
            &ctx,
            "record_observation",
            json!({"kind": "filament", "text": "The black PETG strings."}),
        )
        .await
        .unwrap();

        let lines = crate::PrintLog::new(f.print_log_file())
            .read()
            .await
            .unwrap();
        assert_eq!(lines.len(), 1, "only the observation that names a print");
        match &lines[0] {
            crate::PrintLogEntry::Outcome(o) => {
                assert_eq!(o.request_id, id);
                assert_eq!(o.text, "Hook fits the drawer.");
                assert_eq!(o.by, ObservedBy::Agent);
            }
            other => panic!("expected an outcome line, got {other:?}"),
        }
        assert!(f.observations_file().exists(), "the memory still gets it");
    }

    #[tokio::test]
    async fn nothing_is_written_to_the_print_log_when_it_is_off() {
        let f = Fixture::new();
        let mut deps = f.deps();
        deps.print_log = None;
        let tool = RecordObservation::new(&deps);
        let ctx = f.ctx(PermissionMode::Ask);
        let id = physical_types::PrintRequestId::new().to_string();
        tool.call(
            &ctx,
            json!({"kind": "print", "text": "Hook fits.", "print_request_id": id}),
        )
        .await
        .unwrap();
        assert!(!f.print_log_file().exists());
        assert!(f.observations_file().exists());
    }

    #[tokio::test]
    async fn a_print_log_that_cannot_be_written_is_a_warning_after_the_observation_is_saved() {
        let f = Fixture::new();
        let mut deps = f.deps();
        // A folder where the file should be: appending fails.
        let blocked = f.workspace.join("blocked-log");
        std::fs::create_dir_all(&blocked).unwrap();
        deps.print_log = Some(std::sync::Arc::new(crate::PrintLog::new(blocked)));
        let tool = RecordObservation::new(&deps);
        let id = physical_types::PrintRequestId::new().to_string();
        let out = tool
            .call(
                &f.ctx(PermissionMode::Ask),
                json!({"kind": "print", "text": "Hook fits.", "print_request_id": id}),
            )
            .await
            .unwrap();
        assert_eq!(out["ok"], true);
        assert!(
            out["warning"]
                .as_str()
                .unwrap()
                .contains("Do not record it again")
        );
        assert!(f.observations_file().exists());
    }

    #[tokio::test]
    async fn hand_edits_and_an_empty_memory_are_fine() {
        let f = Fixture::new();
        let r = f.registry();
        let ctx = f.ctx(PermissionMode::Ask);
        let empty = r
            .invoke(&ctx, "recall_observations", json!({}))
            .await
            .unwrap();
        assert_eq!(empty, json!({"matching": 0, "observations": []}));
        r.invoke(
            &ctx,
            "record_observation",
            json!({"kind": "filament", "text": "The black PETG strings above 240 C."}),
        )
        .await
        .unwrap();
        let mut text = std::fs::read_to_string(f.observations_file()).unwrap();
        text.push_str("a note by hand\n");
        std::fs::write(f.observations_file(), text).unwrap();
        let out = r
            .invoke(&ctx, "recall_observations", json!({}))
            .await
            .unwrap();
        assert_eq!(out["matching"], 1);
    }
}
