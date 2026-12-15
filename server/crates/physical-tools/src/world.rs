//! The memory of the physical world: short observations about what exists, what was printed and how it turned out,
//! shared by every agent thread on this machine.
//!
//! It is one file, `<data_dir>/observations.jsonl`, one JSON object per line, outside any repository. Agents add to
//! it with `record_observation` and read it with `recall_observations`; the server adds a line itself when a print
//! ends. An observation either belongs to one project (by its folder) or to the whole machine. The person may read
//! and edit the file by hand: a line that is not an observation is skipped.

use physical_types::{PrintRequestId, Ts};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

/// What an observation is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationKind {
    /// A print: that it ran, and how it turned out.
    Print,
    /// A physical thing that exists: what and where it is, its measured sizes, what it is used for.
    Object,
    /// How a printer behaves: quirks, maintenance, calibration.
    Printer,
    /// How a filament or material behaves.
    Filament,
    /// The room and the setup around the printers.
    Workshop,
    Other,
}

/// Who wrote an observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservedBy {
    Agent,
    /// The server itself, from what it knows for certain (a print ended).
    Server,
}

/// One line of the file.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Observation {
    pub id: String,
    /// Unix time in milliseconds.
    pub at: Ts,
    pub by: ObservedBy,
    pub kind: ObservationKind,
    pub text: String,
    /// The project's folder (canonical absolute path). `None`: it holds for the whole machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub print_request_id: Option<PrintRequestId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
}

impl Observation {
    pub fn new(by: ObservedBy, kind: ObservationKind, text: String) -> Self {
        Self {
            id: format!("obs_{}", uuid::Uuid::now_v7().simple()),
            at: Ts::now(),
            by,
            kind,
            text,
            project: None,
            print_request_id: None,
            thread_id: None,
        }
    }
}

/// The observation file. Shared by the tools and the server's own print logger.
pub struct WorldLog {
    path: PathBuf,
    /// One line at a time, so writers never interleave.
    writing: Mutex<()>,
}

impl WorldLog {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            writing: Mutex::new(()),
        }
    }

    pub async fn append(&self, observation: &Observation) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(observation)?;
        line.push(b'\n');
        let _one_at_a_time = self.writing.lock().await;
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .await?;
        file.write_all(&line).await?;
        file.flush().await
    }

    /// Every observation, oldest first. A missing file is an empty memory.
    pub async fn read(&self) -> std::io::Result<Vec<Observation>> {
        let text = match tokio::fs::read(&self.path).await {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        Ok(text
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect())
    }
}
