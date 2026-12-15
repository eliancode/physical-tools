//! The status of one simulator as agents and the CLI see it. Derived from files and locks every time, never cached,
//! so a crashed install cannot leave a stale "installed" behind.

use crate::store::Progress;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Where a simulator stands. Serialized with a `status` tag, for example `{"status":"installed", ...}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Status {
    NotInstalled,
    /// An install holds the exclusive lock. `progress` is absent if the file vanished or cannot be read.
    Installing {
        progress: Option<Progress>,
    },
    Installed {
        version: String,
        installed_at: String,
        size_bytes: u64,
    },
    /// Installed, but the catalog now pins another version or other specs. Runs still work and say so.
    Outdated {
        installed_version: String,
        catalog_version: String,
    },
    /// An environment without a valid receipt: an interrupted or failed install. Reinstall it.
    Broken {
        reason: String,
    },
}

/// A status together with the copy found on the system. The system copy is information only; it is never used.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SimStatus {
    #[serde(flatten)]
    pub status: Status,
    pub system_copy: Option<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_serializes_flat_with_a_status_tag() {
        let found = SimStatus {
            status: Status::Installed {
                version: "2.24".into(),
                installed_at: "2026-12-08T10:00:00+00:00".into(),
                size_bytes: 9,
            },
            system_copy: None,
        };
        let json = serde_json::to_value(&found).unwrap();
        assert_eq!(json["status"], "installed");
        assert_eq!(json["version"], "2.24");
        assert_eq!(json["system_copy"], serde_json::Value::Null);
        let back: SimStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, found);
    }

    #[test]
    fn not_installed_has_only_the_tag() {
        let json = serde_json::to_value(Status::NotInstalled).unwrap();
        assert_eq!(json, serde_json::json!({"status": "not_installed"}));
    }
}
