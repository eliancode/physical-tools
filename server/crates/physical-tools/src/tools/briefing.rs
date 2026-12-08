//! `physical_briefing`: the full briefing for physical work (`briefing.md`).
//!
//! The server's MCP `instructions` stay one short paragraph, because every session with this server attached
//! carries them, coding threads included. The briefing itself is only read by an agent the person asked for
//! physical work, which the instructions tell it to call first.

use crate::{Tool, ToolContext, ToolError};
use async_trait::async_trait;
use physical_types::permissions::Capability;
use serde_json::{Value, json};

/// The text agents get. The source is `physical-tools/server/briefing.md`; the reasons are in
/// `docs/agents.md`.
pub const BRIEFING: &str = include_str!("../../../../briefing.md");

pub struct PhysicalBriefing;

#[async_trait]
impl Tool for PhysicalBriefing {
    fn name(&self) -> &str {
        "physical_briefing"
    }

    fn description(&self) -> &str {
        "Read this before any physical work in a thread (designing a part, slicing, printing, filament): how to \
         work with the project, where files go, design rules, and how print requests and approvals work. \
         Returns plain text."
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object", "properties": {}, "additionalProperties": false})
    }

    fn capability(&self) -> Capability {
        Capability::ReadWorkspace
    }

    fn annotations(&self) -> Option<Value> {
        Some(json!({"readOnlyHint": true}))
    }

    async fn call(&self, _ctx: &ToolContext, _input: Value) -> Result<Value, ToolError> {
        Ok(Value::String(BRIEFING.to_string()))
    }
}
