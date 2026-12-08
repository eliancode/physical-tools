use super::types::*;
use crate::error::{ApiFailure, ApiResult};
use crate::state::AppState;
use axum::Json;
use axum::extract::{Path, State};
use physical_types::DeviceId;
use physical_types::api::v1::DeviceView;
use physical_types::device::DeviceStatus;
use std::time::Duration;

const STATUS_TIMEOUT: Duration = Duration::from_secs(3);

/// Fresh status, or `Offline` when the device does not answer in time or errors: one broken printer must not
/// make the whole list fail.
async fn status_or_offline(d: &dyn physical_device::PrinterDevice) -> DeviceStatus {
    match tokio::time::timeout(STATUS_TIMEOUT, d.status()).await {
        Ok(Ok(st)) => st,
        Ok(Err(e)) => {
            tracing::warn!(device = %d.info().id, error = %e, "device status failed");
            DeviceStatus::offline(d.info().id.clone())
        }
        Err(_) => DeviceStatus::offline(d.info().id.clone()),
    }
}

pub async fn list(State(s): State<AppState>) -> Json<DeviceList> {
    let views = s.devices.list().into_iter().map(|d| async move {
        DeviceView {
            info: d.info().clone(),
            status: status_or_offline(d.as_ref()).await,
        }
    });
    Json(DeviceList {
        devices: futures::future::join_all(views).await,
    })
}

pub async fn status(
    State(s): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<DeviceStatus>> {
    let id = DeviceId::from(id);
    let d = s
        .devices
        .get(&id)
        .ok_or_else(|| ApiFailure::not_found(format!("device {id}")))?;
    Ok(Json(status_or_offline(d.as_ref()).await))
}
