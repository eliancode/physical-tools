//! Wire types of the plugin protocol (JSON lines). The full description is in
//! `physical-tools/server/docs/device-plugin-protocol.md`.

use crate::DeviceError;
use physical_types::DeviceId;
use physical_types::Ts;
use physical_types::device::{DeviceStatus, PrinterState};
use serde::Deserialize;
use serde_json::Value;

/// The protocol version this server speaks. A plugin reporting a higher one is refused.
pub const PROTOCOL_VERSION: u32 = 1;

/// The error object of a failed response: `{"kind": "unreachable|refused|unsupported|other", "message": "..."}`.
#[derive(Debug, Deserialize)]
pub(crate) struct WireError {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub message: String,
}

impl WireError {
    pub fn into_device_error(self) -> DeviceError {
        let message = if self.message.is_empty() {
            "plugin reported an error".to_string()
        } else {
            self.message
        };
        match self.kind.as_str() {
            "unreachable" => DeviceError::Unreachable(message),
            "refused" => DeviceError::Refused(message),
            "unsupported" => DeviceError::Unsupported(message),
            _ => DeviceError::Other(message),
        }
    }
}

/// A status as a plugin reports it. The server fills in the device id and the timestamp.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct WireStatus {
    pub state: PrinterState,
    #[serde(default)]
    pub progress: Option<f32>,
    #[serde(default)]
    pub layer: Option<u32>,
    #[serde(default)]
    pub total_layers: Option<u32>,
    #[serde(default)]
    pub remaining_s: Option<u32>,
    #[serde(default)]
    pub nozzle_c: Option<f32>,
    #[serde(default)]
    pub bed_c: Option<f32>,
    #[serde(default)]
    pub job_file: Option<String>,
    #[serde(default)]
    pub job_cancelled: Option<bool>,
    #[serde(default)]
    pub message: Option<String>,
}

impl WireStatus {
    pub fn into_status(self, device_id: DeviceId) -> DeviceStatus {
        DeviceStatus {
            device_id,
            state: self.state,
            ts: Ts::now(),
            progress: self.progress.map(|p| p.clamp(0.0, 1.0)),
            layer: self.layer,
            total_layers: self.total_layers,
            remaining_s: self.remaining_s,
            nozzle_c: self.nozzle_c,
            bed_c: self.bed_c,
            job_file: self.job_file,
            job_cancelled: self.job_cancelled.unwrap_or(false),
            message: self.message,
        }
    }
}

/// The result of the `info` handshake.
#[derive(Debug, Deserialize)]
pub(crate) struct WireInfo {
    pub model: String,
    #[serde(default)]
    pub protocol: Option<u32>,
}

/// One line from a plugin's stdout, classified.
pub(crate) enum Incoming {
    Response {
        id: u64,
        result: Result<Value, DeviceError>,
    },
    Status(WireStatus),
    /// A well-formed line this server does not act on (an event kind it does not know).
    Ignored,
}

/// Parses one line. `Err` is a human-readable reason the line is not protocol (it is logged, not fatal).
pub(crate) fn parse_line(line: &str) -> Result<Incoming, String> {
    let value: Value = serde_json::from_str(line).map_err(|e| format!("not JSON: {e}"))?;
    let Value::Object(mut map) = value else {
        return Err("not a JSON object".into());
    };
    if let Some(event) = map.get("event") {
        return match event.as_str() {
            Some("status") => {
                let status = map
                    .remove("status")
                    .ok_or("status event without `status`")?;
                let status: WireStatus =
                    serde_json::from_value(status).map_err(|e| format!("bad status event: {e}"))?;
                Ok(Incoming::Status(status))
            }
            _ => Ok(Incoming::Ignored),
        };
    }
    let id = map
        .get("id")
        .and_then(Value::as_u64)
        .ok_or("neither an event nor a response with a numeric `id`")?;
    let ok = map.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let result = if ok {
        Ok(map.remove("result").unwrap_or(Value::Null))
    } else {
        let error = map
            .remove("error")
            .and_then(|e| serde_json::from_value::<WireError>(e).ok())
            .unwrap_or(WireError {
                kind: "other".into(),
                message: String::new(),
            });
        Err(error.into_device_error())
    };
    Ok(Incoming::Response { id, result })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ok_response() {
        let Ok(Incoming::Response { id, result }) =
            parse_line(r#"{"id":7,"ok":true,"result":{"a":1}}"#)
        else {
            panic!("not a response")
        };
        assert_eq!(id, 7);
        assert_eq!(result.unwrap()["a"], 1);
    }

    #[test]
    fn parses_error_kinds() {
        for (kind, check) in [
            ("unreachable", 0),
            ("refused", 1),
            ("unsupported", 2),
            ("weird", 3),
        ] {
            let line =
                format!(r#"{{"id":1,"ok":false,"error":{{"kind":"{kind}","message":"m"}}}}"#);
            let Ok(Incoming::Response { result, .. }) = parse_line(&line) else {
                panic!()
            };
            let err = result.unwrap_err();
            let got = match err {
                DeviceError::Unreachable(_) => 0,
                DeviceError::Refused(_) => 1,
                DeviceError::Unsupported(_) => 2,
                DeviceError::Other(_) => 3,
            };
            assert_eq!(got, check, "{kind}");
        }
    }

    #[test]
    fn parses_status_event_and_ignores_unknown_events() {
        let Ok(Incoming::Status(s)) = parse_line(
            r#"{"event":"status","status":{"state":"printing","progress":0.5,"layer":3}}"#,
        ) else {
            panic!()
        };
        assert_eq!(s.state, PrinterState::Printing);
        assert_eq!(s.layer, Some(3));
        assert!(matches!(
            parse_line(r#"{"event":"log","text":"hi"}"#),
            Ok(Incoming::Ignored)
        ));
    }

    #[test]
    fn a_stopped_job_is_distinct_from_a_successful_finish() {
        for (text, cancelled) in [
            (r#"{"state":"finished","job_cancelled":true}"#, true),
            (r#"{"state":"finished"}"#, false),
        ] {
            let wire: WireStatus = serde_json::from_str(text).unwrap();
            let status = wire.into_status(DeviceId::new());
            assert_eq!(status.job_cancelled, cancelled);
            let json = serde_json::to_value(&status).unwrap();
            assert_eq!(json.get("job_cancelled").is_some(), cancelled);
            assert_eq!(
                serde_json::from_value::<DeviceStatus>(json).unwrap(),
                status
            );
        }
    }

    #[test]
    fn rejects_junk() {
        assert!(parse_line("hello").is_err());
        assert!(parse_line("[1]").is_err());
        assert!(parse_line(r#"{"nothing":1}"#).is_err());
        assert!(parse_line(r#"{"event":"status"}"#).is_err());
    }
}
