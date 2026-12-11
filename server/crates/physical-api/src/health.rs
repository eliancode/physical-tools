//! `GET /health` and `GET /api/versions`: the same for every API version.

use crate::state::AppState;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use physical_types::api::{DeviceHealth, Health, SUPPORTED_VERSIONS, VersionsResponse};
use physical_types::device::PrinterState;
use std::path::Path;
use std::time::Duration;

const DEVICE_TIMEOUT: Duration = Duration::from_secs(2);
/// Below this a client is told to look at the disk.
const LOW_DISK_BYTES: u64 = 2 * 1024 * 1024 * 1024;

pub async fn versions(State(s): State<AppState>) -> Json<VersionsResponse> {
    Json(VersionsResponse {
        server_version: s.meta.version.clone(),
        supported: SUPPORTED_VERSIONS.iter().map(|v| v.to_string()).collect(),
    })
}

/// 200 with `ok: true` when the server can do its job, 503 with `ok: false` when the event log or a core service
/// fails. An unreachable printer is a warning, not a failure: the server itself is fine.
pub async fn health(State(s): State<AppState>) -> (StatusCode, Json<Health>) {
    let h = collect(&s).await;
    let status = if h.ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(h))
}

pub async fn collect(s: &AppState) -> Health {
    let mut ok = true;
    let mut warnings = s.health_warnings.warnings();

    let event_seq = match s.events.head_seq().await {
        Ok(n) => n,
        Err(e) => {
            tracing::error!(error = %e, "health: event log unavailable");
            ok = false;
            warnings.push("the event log is unavailable".into());
            0
        }
    };

    let probes = s.devices.list().into_iter().map(|d| async move {
        let info = d.info().clone();
        let reachable = match tokio::time::timeout(DEVICE_TIMEOUT, d.status()).await {
            Ok(Ok(st)) => st.state != PrinterState::Offline,
            _ => false,
        };
        DeviceHealth {
            device_id: info.id,
            name: info.name,
            reachable,
        }
    });
    let devices = futures::future::join_all(probes).await;
    for d in devices.iter().filter(|d| !d.reachable) {
        warnings.push(format!("device {} is unreachable", d.name));
    }

    let print_requests_waiting = match s.printing.queue().await {
        Ok(q) => q.awaiting_review.len() as u32,
        Err(e) => {
            tracing::error!(error = %e, "health: reading the print queue failed");
            ok = false;
            warnings.push("the print manager is failing".into());
            0
        }
    };

    let dir = s.meta.data_dir.clone();
    let disk_free_bytes = tokio::task::spawn_blocking(move || disk_free_bytes(&dir))
        .await
        .ok()
        .flatten();
    match disk_free_bytes {
        Some(free) if free < LOW_DISK_BYTES => {
            warnings.push(format!("low disk space: {} MiB free", free / (1024 * 1024)))
        }
        None => warnings.push("free disk space could not be read".into()),
        _ => {}
    }

    Health {
        ok,
        server_version: s.meta.version.clone(),
        uptime_s: s.meta.started.elapsed().as_secs(),
        event_seq,
        devices,
        print_requests_waiting,
        disk_free_bytes,
        warnings,
    }
}

/// Bytes available to this user on the filesystem holding `path` (or its nearest existing parent).
#[cfg(unix)]
pub fn disk_free_bytes(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let mut p = path;
    while !p.exists() {
        p = p.parent()?;
    }
    let c = CString::new(p.as_os_str().as_bytes()).ok()?;
    let mut st = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: `c` is a valid NUL-terminated path and `st` points to writable memory of the right type.
    let rc = unsafe { libc::statvfs(c.as_ptr(), st.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: statvfs returned 0, so it filled the struct.
    let st = unsafe { st.assume_init() };
    #[allow(clippy::unnecessary_cast)]
    Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

#[cfg(not(unix))]
pub fn disk_free_bytes(_path: &Path) -> Option<u64> {
    None
}
