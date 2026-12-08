use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

/// Unix time in milliseconds.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct Ts(pub i64);

impl Ts {
    pub fn now() -> Self {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        Ts(ms)
    }
}

macro_rules! id_type {
    ($(#[$m:meta])* $name:ident, $prefix:literal) => {
        $(#[$m])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            pub const PREFIX: &'static str = $prefix;
            /// A new time-ordered id, e.g. `dev_01926f...`.
            pub fn new() -> Self {
                Self(format!("{}_{}", $prefix, uuid::Uuid::now_v7().simple()))
            }
            pub fn as_str(&self) -> &str { &self.0 }
        }
        impl Default for $name { fn default() -> Self { Self::new() } }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.0) }
        }
        impl From<&str> for $name { fn from(s: &str) -> Self { Self(s.to_string()) } }
        impl From<String> for $name { fn from(s: String) -> Self { Self(s) } }
    };
}

id_type!(/// A connected appliance (a printer first).
    DeviceId, "dev");
id_type!(/// An agent's request to print something, and everything a person reviews before it prints.
    PrintRequestId, "preq");
id_type!(/// A spool of filament.
    SpoolId, "spool");

/// A large file in the blob store (STEP, G-code, mesh). Content-addressed: the id is the SHA-256 in hex.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct BlobRef {
    pub sha256: String,
    pub size: u64,
    /// File name hint for downloads and clients (`part.gcode`); not part of identity.
    pub name: Option<String>,
    /// Media type hint (`text/x.gcode`, `model/step`, `model/stl`).
    pub media_type: Option<String>,
}

/// Which stream of events a row belongs to. The key is the string form (`dev:dev_...`), stable on disk.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum StreamId {
    Server,
    PrintRequest(PrintRequestId),
    Device(DeviceId),
    Spool(SpoolId),
}

impl StreamId {
    pub fn key(&self) -> String {
        match self {
            StreamId::Server => "server".into(),
            StreamId::PrintRequest(i) => format!("preq:{i}"),
            StreamId::Device(i) => format!("dev:{i}"),
            StreamId::Spool(i) => format!("spool:{i}"),
        }
    }
    pub fn from_key(key: &str) -> Option<Self> {
        if key == "server" {
            return Some(StreamId::Server);
        }
        let (kind, id) = key.split_once(':')?;
        Some(match kind {
            "preq" => StreamId::PrintRequest(id.into()),
            "dev" => StreamId::Device(id.into()),
            "spool" => StreamId::Spool(id.into()),
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stream_key_round_trips() {
        for s in [
            StreamId::Server,
            StreamId::PrintRequest(PrintRequestId::new()),
            StreamId::Device(DeviceId::new()),
            StreamId::Spool(SpoolId::new()),
        ] {
            assert_eq!(StreamId::from_key(&s.key()), Some(s));
        }
        assert_eq!(StreamId::from_key("nonsense"), None);
    }
    #[test]
    fn ids_are_prefixed_and_unique() {
        let a = DeviceId::new();
        assert!(a.as_str().starts_with("dev_"));
        assert_ne!(a, DeviceId::new());
    }
}
