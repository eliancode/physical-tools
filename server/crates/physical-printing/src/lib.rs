//! The print manager: print requests, the shared queue, availability and filament.
//!
//! [`PrintManager`] implements [`PrintService`] as a **projection over the event log**. `PrintManager::open`
//! replays the log to rebuild the requests, the queue order and the spools; every change after that is first
//! appended as an event (`PrintRequestFiled`, `PrintRequestMoved` with its `Actor`, `PrintQueueReordered`,
//! `SpoolAdded/Loaded/Removed`, `FilamentUsed`, `DeviceStateChanged`) and then applied, so a replay always gives
//! the same state. The one function that applies events is `State::apply`.
//!
//! Rules this crate enforces (and tests):
//! - The only way a request leaves `AwaitingReview` is `approve`, `decline` or `cancel`. Every move goes through
//!   `PrintRequestState::can_become`.
//! - **Who may call what is decided in the tool layer, not here.** Since v1 (2026-12-07) the MCP tools hold the
//!   whole `PrintService`: `start_print` approves and starts, `cancel_print` stops. Both need the `start_print`
//!   capability, which no permission mode grants, and are set to ask every time in the agent's harness, so a person
//!   approves each call. [`AgentPrintPort`] is the narrower door (file, read, withdraw) for callers that need no more.
//! - `start_next` needs `bed_clear && filament_loaded` from a person, a printer that accepts a job and has none
//!   armed or running, and the request's G-code hash to still match what was reviewed. Nothing else starts a
//!   real print. One job at a time per printer. If sending or starting fails the request ends `Failed`; it is
//!   never left `Armed`, not even across a restart.
//! - Filing a request runs the G-code analysis on the file itself and refuses a failing report. The summary comes
//!   from the report, never from the agent.
//! - When a running job finishes, deduct the grams from the loaded spool and log `FilamentUsed`.
//!
//! The G-code analysis is injected as a [`GcodeAnalyzer`] ([`StockAnalyzer`] calls `physical_gcode::analyze`).
//!
//! Beyond the trait: [`PrintManager::spawn_watchers`] (printer watchers and the expiry timer),
//! [`PrintManager::observe_status`], [`PrintManager::expire_stale`], [`PrintManager::device_availability`],
//! [`PrintManager::list_requests`], [`PrintManager::waiting_count`].

mod agent;
mod analyzer;
mod manager;
mod state;
mod watcher;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod testutil;

pub use agent::AgentPrintPort;
pub use analyzer::{GcodeAnalyzer, StockAnalyzer};
pub use manager::{DEFAULT_REVIEW_MAX_AGE, PrintConfig, PrintManager};
pub use watcher::Watchers;

use async_trait::async_trait;
use physical_types::api::v1::{AddSpool, QueueView};
use physical_types::filament::Spool;
use physical_types::printing::PrintRequest;
use physical_types::*;

pub type Result<T> = std::result::Result<T, PrintError>;

#[derive(Debug, thiserror::Error)]
pub enum PrintError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("refused: {0}")]
    Refused(String),
    #[error("{0}")]
    Other(String),
}

/// What an agent (through a tool) gives to file a request. The summary is computed by the server, not trusted.
#[derive(Clone, Debug)]
pub struct NewPrintRequest {
    pub device_id: DeviceId,
    pub title: String,
    pub note: String,
    pub model: Option<BlobRef>,
    pub gcode: BlobRef,
    pub material: String,
    pub preset_family: String,
    pub settings: std::collections::BTreeMap<String, String>,
    pub spool_id: Option<SpoolId>,
}

#[async_trait]
pub trait PrintService: Send + Sync {
    /// Agent-callable (only through [`AgentPrintPort`]): file a request for review. The summary and checks come
    /// from the G-code itself.
    async fn file_request(&self, new: NewPrintRequest) -> Result<PrintRequest>;
    async fn get(&self, id: &PrintRequestId) -> Result<PrintRequest>;
    async fn queue(&self) -> Result<QueueView>;

    // ---- person-only; the API calls these, no agent tool does ----
    async fn approve(&self, id: &PrintRequestId) -> Result<PrintRequest>;
    async fn decline(&self, id: &PrintRequestId, reason: Option<String>) -> Result<PrintRequest>;
    async fn cancel(
        &self,
        id: &PrintRequestId,
        by: physical_types::event::Actor,
    ) -> Result<PrintRequest>;
    async fn reorder(&self, order: Vec<PrintRequestId>) -> Result<()>;
    /// The person starts the next approved request on `device_id` (or a given one first in the queue).
    async fn start_next(
        &self,
        device_id: &DeviceId,
        bed_clear: bool,
        filament_loaded: bool,
        level_bed: bool,
    ) -> Result<PrintRequest>;

    // ---- filament ----
    async fn spools(&self) -> Result<Vec<Spool>>;
    async fn add_spool(&self, new: AddSpool) -> Result<Spool>;
    async fn load_spool(&self, spool_id: &SpoolId, device_id: Option<DeviceId>) -> Result<()>;
    async fn remove_spool(&self, spool_id: &SpoolId) -> Result<()>;
}
