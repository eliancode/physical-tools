//! Supervised worker processes (slicers, Python geometry and simulation) behind a JSON-lines protocol, so a hung or
//! crashing worker cannot take the server down. CONTRACT written by the scaffold; the owner implements the
//! pool and the slicer and may add to it, keeping these signatures.

mod orca;
mod pool;
mod presets;
mod process;
mod render;
mod thumbnail;

pub use orca::{OrcaConfig, OrcaSlicer, find_binary};
pub use pool::{PoolConfig, WorkerPool};

use async_trait::async_trait;
use physical_types::BlobRef;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;

pub type Result<T> = std::result::Result<T, WorkerError>;

#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    #[error("worker {0} is not available: {1}")]
    Unavailable(String, String),
    #[error("worker timed out after {0:?}")]
    Timeout(Duration),
    #[error("worker crashed: {0}")]
    Crashed(String),
    #[error("worker reported: {0}")]
    Reported(String),
}

/// How to start one kind of worker. The protocol: one JSON request per line on stdin
/// `{"id": n, "method": "...", "params": {...}}`, one JSON reply per line on stdout `{"id": n, "result": ...}` or
/// `{"id": n, "error": "..."}`. stderr is logged. The pool restarts a crashed worker and kills one that times out.
#[derive(Clone, Debug)]
pub struct WorkerSpec {
    pub name: String,
    pub command: Vec<String>,
    pub cwd: Option<PathBuf>,
}

#[async_trait]
pub trait WorkerCaller: Send + Sync {
    async fn call(
        &self,
        worker: &str,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    Fine,
    Optimal,
    Standard,
    Strength,
    Draft,
    ExtraDraft,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SliceRequest {
    /// STL or 3MF in the blob store.
    pub model: BlobRef,
    /// Preset family, e.g. `elegoo-cc2`.
    pub preset_family: String,
    pub material: String,
    pub quality: Quality,
    pub supports: bool,
    /// Extra Orca settings as name → value, applied last.
    pub overrides: std::collections::BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SliceResult {
    pub gcode: BlobRef,
    pub log: String,
}

/// The unified slicing interface agents see. OrcaSlicer is behind it; nothing else may depend on Orca.
#[async_trait]
pub trait Slicer: Send + Sync {
    async fn slice(&self, req: SliceRequest) -> Result<SliceResult>;
    /// Preset families and the names a person or agent can pick.
    fn presets(&self) -> Vec<PresetFamily>;
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PresetFamily {
    pub family: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bed_mm: Option<[f32; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bed_origin: Option<[f32; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nozzle_mm: Option<f32>,
    pub materials: Vec<String>,
    pub qualities: Vec<Quality>,
}
