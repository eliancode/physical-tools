//! What every handler shares: the services (as trait objects) plus a little server metadata.

use physical_device::DeviceLookup;
use physical_printing::PrintService;
use physical_store::{BlobStore, EventStore};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

/// Picks the `Content-Type` for `GET /v1/blobs/{sha256}`. The blob store keeps only bytes, so the default
/// ([`SniffingBlobMeta`]) recognizes the few formats the server deals with; the integration may pass a lookup
/// backed by the `BlobRef.media_type` values in the event log.
pub trait BlobMetaLookup: Send + Sync {
    fn content_type(&self, sha256: &str, bytes: &[u8]) -> String;
}

/// Recognizes STEP, STL (ASCII and binary), G-code, glTF binary and PNG by content. Never returns anything a
/// browser would run (no HTML, no SVG), so a blob cannot become a script.
pub struct SniffingBlobMeta;

impl BlobMetaLookup for SniffingBlobMeta {
    fn content_type(&self, _sha256: &str, bytes: &[u8]) -> String {
        sniff(bytes).to_string()
    }
}

fn sniff(b: &[u8]) -> &'static str {
    let head = &b[..b.len().min(1024)];
    let text = std::str::from_utf8(head).ok();
    if head.starts_with(b"ISO-10303-21") {
        "model/step"
    } else if head.starts_with(b"glTF") {
        "model/gltf-binary"
    } else if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if text.is_some_and(|t| t.trim_start().starts_with("solid") && t.contains("facet"))
        || is_binary_stl(b)
    {
        "model/stl"
    } else if text.is_some_and(looks_like_gcode) {
        "text/x.gcode"
    } else {
        "application/octet-stream"
    }
}

/// An 80-byte header, a u32 triangle count, then exactly 50 bytes per triangle.
fn is_binary_stl(b: &[u8]) -> bool {
    if b.len() < 84 {
        return false;
    }
    let n = u32::from_le_bytes([b[80], b[81], b[82], b[83]]) as u64;
    n > 0 && b.len() as u64 == 84 + n * 50
}

fn looks_like_gcode(t: &str) -> bool {
    t.lines().take(40).any(|l| {
        let l = l.trim_start();
        l.starts_with("G28")
            || l.starts_with("G1 ")
            || l.starts_with("M104")
            || l.starts_with("M140")
    })
}

/// Problems worth showing in a client, from outside this crate (a missing worker, a CLI that is not signed in).
/// Called on every `GET /health`, so it must be quick.
pub trait HealthWarnings: Send + Sync {
    fn warnings(&self) -> Vec<String>;
}

impl<F: Fn() -> Vec<String> + Send + Sync> HealthWarnings for F {
    fn warnings(&self) -> Vec<String> {
        self()
    }
}

struct NoWarnings;
impl HealthWarnings for NoWarnings {
    fn warnings(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Server facts the API reports.
#[derive(Clone)]
pub struct ServerMeta {
    pub started: Instant,
    pub version: String,
    /// Where `events.sqlite` and `blobs/` live; `/health` reports free space under it.
    pub data_dir: PathBuf,
}

#[derive(Clone)]
pub struct AppState {
    pub events: Arc<dyn EventStore>,
    pub blobs: Arc<dyn BlobStore>,
    pub devices: Arc<dyn DeviceLookup>,
    pub printing: Arc<dyn PrintService>,
    pub blob_meta: Arc<dyn BlobMetaLookup>,
    pub health_warnings: Arc<dyn HealthWarnings>,
    pub meta: ServerMeta,
    /// Cancelled when the server shuts down; open WebSockets watch it so a graceful shutdown does not hang on them.
    pub shutdown: CancellationToken,
}

impl AppState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        events: Arc<dyn EventStore>,
        blobs: Arc<dyn BlobStore>,
        devices: Arc<dyn DeviceLookup>,
        printing: Arc<dyn PrintService>,
        data_dir: PathBuf,
        server_version: impl Into<String>,
    ) -> Self {
        Self {
            events,
            blobs,
            devices,
            printing,
            blob_meta: Arc::new(SniffingBlobMeta),
            health_warnings: Arc::new(NoWarnings),
            meta: ServerMeta {
                started: Instant::now(),
                version: server_version.into(),
                data_dir,
            },
            shutdown: CancellationToken::new(),
        }
    }

    pub fn with_blob_meta(mut self, m: Arc<dyn BlobMetaLookup>) -> Self {
        self.blob_meta = m;
        self
    }

    pub fn with_health_warnings(mut self, w: Arc<dyn HealthWarnings>) -> Self {
        self.health_warnings = w;
        self
    }

    pub fn with_shutdown(mut self, token: CancellationToken) -> Self {
        self.shutdown = token;
        self
    }
}
