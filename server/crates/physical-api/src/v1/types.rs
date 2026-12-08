//! v1 bodies that only this crate needs. They sit beside the shared ones in `physical_types::api::v1`; when a client
//! needs one generated, it is part of `physical-server print-schema` (see `crate::schema`).

use physical_types::api::v1::DeviceView;
use physical_types::{DeviceId, PrintRequestId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct DeviceList {
    pub devices: Vec<DeviceView>,
}

/// New order of the approved requests, first to print first. Must list exactly the queued requests.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct ReorderQueue {
    pub order: Vec<PrintRequestId>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct LoadSpool {
    /// The printer the spool goes into. Omit to mark it as unloaded.
    pub device_id: Option<DeviceId>,
}

/// Query of `GET /v1/stream`.
#[derive(Clone, Debug, Deserialize)]
pub struct StreamQuery {
    #[serde(default)]
    pub after: i64,
}

/// Query of `POST /v1/devices/{id}/start-next`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct StartQuery {
    /// Run the printer's full bed leveling first. A per-print choice, off by default.
    #[serde(default)]
    pub level_bed: bool,
}
