//! Persistence: the append-only event log and the blob store.
//!
//! # The append-only rule
//!
//! The event log is only ever **appended to**. Rows are never updated, deleted or rewritten, and there are no data
//! migrations: the schema is versioned (`PRAGMA user_version`) so an incompatible database is refused rather than
//! altered, but stored rows are never touched. SQLite triggers enforce this at the database level. Differences
//! between old and new event shapes are handled by the code that *reads* (see `physical_types::event`), and a row whose
//! type this build does not know is kept and read back as `Event::Unknown` with its JSON intact.
//!
//! Blobs are content-addressed by SHA-256 and therefore immutable: the same bytes always land in the same file.
//!
//! [`Store::open`] opens both under one data directory; [`SqliteEventStore`] and [`LocalBlobStore`] can also be
//! used on their own.

mod blobs;
mod sqlite;

pub use blobs::LocalBlobStore;
pub use sqlite::SqliteEventStore;

use async_trait::async_trait;
use bytes::Bytes;
use physical_types::event::{Event, StoredEvent};
use physical_types::{BlobRef, StreamId};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::broadcast;

pub type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("storage error: {0}")]
    Other(String),
}

/// The append-only log. Rows are never updated or deleted.
#[async_trait]
pub trait EventStore: Send + Sync {
    /// Append events to one stream atomically; returns them as stored (with `seq` and `ts`). Also broadcasts them.
    async fn append(&self, stream: &StreamId, events: Vec<Event>) -> Result<Vec<StoredEvent>>;
    async fn read_stream(&self, stream: &StreamId, after_seq: i64) -> Result<Vec<StoredEvent>>;
    /// Every stream, in `seq` order, `seq > after_seq`, at most `limit` rows.
    async fn read_all(&self, after_seq: i64, limit: usize) -> Result<Vec<StoredEvent>>;
    /// Highest `seq`, or 0 when empty.
    async fn head_seq(&self) -> Result<i64>;
    /// Live feed of newly appended rows (for the WebSocket stream and projections).
    fn subscribe(&self) -> broadcast::Receiver<StoredEvent>;
}

/// Large files: STEP, G-code, meshes. Content-addressed by SHA-256. The database only references them.
/// Designed as an interface so a NAS or object store is a swap later, not a rewrite.
#[async_trait]
pub trait BlobStore: Send + Sync {
    async fn put(
        &self,
        data: Bytes,
        name: Option<String>,
        media_type: Option<String>,
    ) -> Result<BlobRef>;
    async fn get(&self, sha256: &str) -> Result<Bytes>;
    async fn exists(&self, sha256: &str) -> Result<bool>;
    /// A real file path for tools that need one (the slicer). Local stores return it; remote stores copy to a cache.
    async fn local_path(&self, sha256: &str) -> Result<PathBuf>;
}

/// Both stores, opened under one data directory (`<data_dir>/events.sqlite` and `<data_dir>/blobs/`).
#[derive(Clone)]
pub struct Store {
    pub events: Arc<dyn EventStore>,
    pub blobs: Arc<dyn BlobStore>,
}

impl Store {
    /// Create the data directory if needed and open (or create) both stores. Blocking: call it at startup, or from
    /// `spawn_blocking`.
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self> {
        let dir = data_dir.as_ref();
        std::fs::create_dir_all(dir)
            .map_err(|e| StoreError::Other(format!("create {}: {e}", dir.display())))?;
        let events = SqliteEventStore::open(dir.join("events.sqlite"))?;
        let blobs = LocalBlobStore::open(dir.join("blobs"))?;
        Ok(Self {
            events: Arc::new(events),
            blobs: Arc::new(blobs),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn store_open_creates_layout_and_works() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("nested").join("data");
        let store = Store::open(&data).unwrap();
        assert!(data.join("events.sqlite").is_file());
        assert!(data.join("blobs").is_dir());
        assert_eq!(store.events.head_seq().await.unwrap(), 0);
        let r = store
            .blobs
            .put(Bytes::from_static(b"x"), None, None)
            .await
            .unwrap();
        assert!(store.blobs.exists(&r.sha256).await.unwrap());
    }
}
