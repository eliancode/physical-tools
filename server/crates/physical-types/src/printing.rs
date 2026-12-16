//! Print requests: an agent asks, a person reviews and approves, the person arms (bed clear), the printer runs.
//!
//! A person arms every real print, twice, in the two places only they can judge (`notes/print-autonomy.md`):
//! the plan (approve) and the printer (start, once the bed is clear). Agents can file a request; nothing an
//! agent can call moves a request past `AwaitingReview`.

use crate::ids::*;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PrintRequestState {
    /// The agent is still assembling it.
    Drafted,
    /// Filed; waiting for the person.
    AwaitingReview,
    /// The person approved the plan. It sits in the shared print queue.
    Approved,
    /// The person said the bed is clear and the filament is loaded; the job is being sent.
    Armed,
    Running,
    Done,
    Failed,
    Declined,
    /// Withdrawn by the agent or the person before it ran, or stopped while running.
    Cancelled,
    /// Nobody answered in time.
    Expired,
}

impl PrintRequestState {
    pub fn is_terminal(self) -> bool {
        use PrintRequestState::*;
        matches!(self, Done | Failed | Declined | Cancelled | Expired)
    }

    /// The only allowed moves. Everything else is refused by the print manager.
    pub fn can_become(self, next: PrintRequestState) -> bool {
        use PrintRequestState::*;
        matches!(
            (self, next),
            (Drafted, AwaitingReview)
                | (Drafted, Cancelled)
                | (AwaitingReview, Approved)
                | (AwaitingReview, Declined)
                | (AwaitingReview, Expired)
                | (AwaitingReview, Cancelled)
                | (Approved, Armed)
                | (Approved, Cancelled)
                | (Armed, Running)
                | (Armed, Failed) // the send failed
                | (Armed, Cancelled)
                | (Running, Done)
                | (Running, Failed)
                | (Running, Cancelled)
        )
    }
}

/// The standardized key values at the top of every request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PrintSummary {
    pub weight_g: f32,
    pub time_s: u32,
    pub layers: u32,
    pub material: String,
    pub nozzle_c: f32,
    pub bed_c: f32,
    /// Slicer preset family and the names the requester picked, e.g. `quality: standard`.
    pub preset_family: String,
    /// Every other slicer setting that matters, as name → value.
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
    /// Width, depth and height of what the G-code prints, from its extruding moves. `None` in requests filed before
    /// it was recorded.
    #[serde(default)]
    pub size_mm: Option<[f32; 3]>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PrintRequest {
    pub id: PrintRequestId,
    pub device_id: DeviceId,
    /// What the requester says this print is for.
    pub title: String,
    pub note: String,
    /// The designed model, for the 3D preview.
    pub model: Option<BlobRef>,
    /// The sliced file that will be sent. What prints is exactly what was reviewed: the queue checks its hash.
    pub gcode: BlobRef,
    pub summary: PrintSummary,
    /// The spool the person is expected to have loaded.
    pub spool_id: Option<SpoolId>,
    pub state: PrintRequestState,
    pub created: Ts,
    pub updated: Ts,
    /// Why it ended badly or was declined.
    pub reason: Option<String>,
}

impl PrintRequest {
    /// The name the sliced file has on the printer. A person reads it on the printer's screen, so it starts with
    /// the title; the end of the id keeps it unique and lets the server recognize a job started there.
    pub fn printer_file(&self) -> String {
        let words: String = self
            .title
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    ' '
                }
            })
            .collect();
        let mut name = words.split_whitespace().collect::<Vec<_>>().join("-");
        name.truncate(40);
        let name = name.trim_end_matches('-');
        let name = if name.is_empty() { "print" } else { name };
        let id: Vec<char> = self.id.as_str().chars().collect();
        let tail: String = id[id.len().saturating_sub(6)..].iter().collect();
        format!("{name}-{tail}.gcode")
    }
}

/// A start a person confirmed for later: "the bed is clear, but do not print before `at`".
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ScheduledStart {
    pub device_id: DeviceId,
    /// The one request the person confirmed. Reordering the queue does not change what starts.
    pub request_id: PrintRequestId,
    pub at: Ts,
    pub level_bed: bool,
}

#[cfg(test)]
mod tests {
    use super::PrintRequestState::*;
    #[test]
    fn nothing_skips_a_person() {
        // An agent-filed request can only reach `Approved` from `AwaitingReview`, and only `Approved` can be armed.
        assert!(!Drafted.can_become(Approved));
        assert!(!Drafted.can_become(Armed));
        assert!(!AwaitingReview.can_become(Armed));
        assert!(!AwaitingReview.can_become(Running));
        assert!(
            Approved.can_become(Armed) && Armed.can_become(Running) && Running.can_become(Done)
        );
    }
    #[test]
    fn terminal_states_are_final() {
        for t in [Done, Failed, Declined, Cancelled, Expired] {
            assert!(t.is_terminal());
            for n in [
                Drafted,
                AwaitingReview,
                Approved,
                Armed,
                Running,
                Done,
                Failed,
                Declined,
                Cancelled,
                Expired,
            ] {
                assert!(!t.can_become(n), "{t:?} -> {n:?}");
            }
        }
    }
}
