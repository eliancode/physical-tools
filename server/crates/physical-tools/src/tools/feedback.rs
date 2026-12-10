//! `file_feedback`: an agent's complaint or feature request about physical-tools itself.
//!
//! Open in every mode and never asks the person: it only adds one line to a file of the server's own. The file is
//! `<data_dir>/feedback.jsonl`, one JSON object per line, outside any repository, because what an agent writes may
//! name the person's other projects.

use super::{ToolDeps, failed, parse_input};
use crate::{Tool, ToolContext, ToolError};
use async_trait::async_trait;
use physical_types::Ts;
use physical_types::permissions::Capability;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

const MAX_TITLE_CHARS: usize = 120;
const MAX_DETAILS_CHARS: usize = 4000;
/// For `tool` and `thread_id`, which are names.
const MAX_NAME_CHARS: usize = 100;

pub struct FileFeedback {
    path: PathBuf,
    /// One line at a time, so calls from several threads never interleave.
    writing: Mutex<()>,
}

impl FileFeedback {
    pub(super) fn new(deps: &ToolDeps) -> Self {
        Self {
            path: deps.feedback_file.clone(),
            writing: Mutex::new(()),
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Complaint,
    FeatureRequest,
}

#[derive(Deserialize)]
struct Input {
    kind: Kind,
    title: String,
    details: String,
    tool: Option<String>,
    thread_id: Option<String>,
}

/// One line of the file.
#[derive(Serialize)]
struct Entry {
    id: String,
    /// Unix time in milliseconds.
    at: Ts,
    server_version: &'static str,
    kind: Kind,
    title: String,
    details: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_id: Option<String>,
}

/// `text` trimmed, refused when it is longer than `max` characters.
fn within(field: &str, text: &str, max: usize) -> Result<String, ToolError> {
    let text = text.trim();
    let len = text.chars().count();
    if len > max {
        return Err(ToolError::InvalidInput(format!(
            "`{field}` is {len} characters; the limit is {max}. Shorten it and call the tool again."
        )));
    }
    Ok(text.to_string())
}

#[async_trait]
impl Tool for FileFeedback {
    fn name(&self) -> &str {
        "file_feedback"
    }

    fn description(&self) -> &str {
        "File a complaint or a feature request about these physical tools, for the people who maintain them. Use \
         it freely, without asking the person: when a tool failed or surprised you, an error or description \
         misled you, you had to work around something, or a tool or option you needed does not exist. One call \
         per problem, with what you were doing and what would have helped. It does not fix anything now, so carry \
         on with your task."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["kind", "title", "details"],
            "properties": {
                "kind": {"type": "string", "enum": ["complaint", "feature_request"], "description": "`complaint`: something that exists is broken, confusing or in the way. `feature_request`: something is missing."},
                "title": {"type": "string", "description": "The problem or wish in one line, at most 120 characters."},
                "details": {"type": "string", "description": "What you were doing, what happened, and what would have helped. At most 4000 characters. No secrets."},
                "tool": {"type": "string", "description": "Optional: the tool it is about, e.g. `slice_model`."},
                "thread_id": {"type": "string", "description": "Optional: your thread id (`echo $T3CODE_THREAD_ID`), so the maintainer can see what happened."}
            },
            "additionalProperties": false
        })
    }

    fn capability(&self) -> Capability {
        Capability::Feedback
    }

    fn annotations(&self) -> Option<Value> {
        Some(json!({"destructiveHint": false, "readOnlyHint": false}))
    }

    async fn call(&self, _ctx: &ToolContext, input: Value) -> Result<Value, ToolError> {
        let input: Input = parse_input(self.name(), input)?;
        let title = within("title", &input.title, MAX_TITLE_CHARS)?;
        let details = within("details", &input.details, MAX_DETAILS_CHARS)?;
        if title.is_empty() || details.is_empty() {
            return Err(ToolError::InvalidInput(
                "`title` and `details` must not be empty.".into(),
            ));
        }
        let optional = |field: &str, v: Option<String>| -> Result<Option<String>, ToolError> {
            let v = within(field, v.as_deref().unwrap_or_default(), MAX_NAME_CHARS)?;
            Ok(Some(v).filter(|v| !v.is_empty()))
        };
        let entry = Entry {
            id: format!("fb_{}", uuid::Uuid::now_v7().simple()),
            at: Ts::now(),
            server_version: env!("CARGO_PKG_VERSION"),
            kind: input.kind,
            title,
            details,
            tool: optional("tool", input.tool)?,
            thread_id: optional("thread_id", input.thread_id)?,
        };
        let mut line = serde_json::to_vec(&entry).map_err(|e| failed("Saving the feedback", e))?;
        line.push(b'\n');

        let _one_at_a_time = self.writing.lock().await;
        let append = async {
            let mut file = tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .await?;
            file.write_all(&line).await?;
            file.flush().await
        };
        append.await.map_err(|e| failed("Saving the feedback", e))?;
        Ok(
            json!({"ok": true, "feedback_id": entry.id, "message": "Recorded for the maintainers. Carry on with your task."}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::*;
    use physical_types::permissions::PermissionMode;

    #[tokio::test]
    async fn each_call_appends_one_line_even_in_ask_mode() {
        let f = Fixture::new();
        let r = f.registry();
        let ctx = f.ctx(PermissionMode::Ask);
        r.invoke(
            &ctx,
            "file_feedback",
            json!({"kind": "complaint", "title": " Slicing is slow ", "details": "two\nlines", "tool": "slice_model", "thread_id": " "}),
        )
        .await
        .unwrap();
        let second = r
            .invoke(
                &ctx,
                "file_feedback",
                json!({"kind": "feature_request", "title": "Pause", "details": "A pause tool."}),
            )
            .await
            .unwrap();

        let text = std::fs::read_to_string(f.feedback_file()).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["kind"], "complaint");
        assert_eq!(lines[0]["title"], "Slicing is slow");
        assert_eq!(lines[0]["details"], "two\nlines");
        assert_eq!(lines[0]["tool"], "slice_model");
        assert!(lines[0].get("thread_id").is_none());
        assert_eq!(lines[1]["id"], second["feedback_id"]);
    }

    #[tokio::test]
    async fn empty_and_oversized_feedback_is_refused_and_not_written() {
        let f = Fixture::new();
        let tool = FileFeedback::new(&f.deps());
        let ctx = f.ctx(PermissionMode::Plan);
        for bad in [
            json!({"kind": "complaint", "title": "  ", "details": "x"}),
            json!({"kind": "complaint", "title": "x", "details": ""}),
            json!({"kind": "complaint", "title": "x".repeat(121), "details": "x"}),
            json!({"kind": "complaint", "title": "x", "details": "x".repeat(4001)}),
            json!({"kind": "complaint", "title": "x", "details": "x", "tool": "x".repeat(101)}),
        ] {
            assert!(matches!(
                tool.call(&ctx, bad).await,
                Err(ToolError::InvalidInput(_))
            ));
        }
        assert!(!f.feedback_file().exists());
    }
}
