//! Driver config and the access code.
//!
//! The access code is a secret: it comes from a file (or an environment variable the config names), is held in
//! [`AccessCode`], whose `Debug` is redacted and which has no `Display`, and is never put in a log line or an error.

use physical_device::DeviceError;
use serde::Deserialize;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

/// The printer's LAN access code (the password of its MQTT login and the `X-Token` of an upload).
#[derive(Clone)]
pub struct AccessCode(Arc<str>);

impl AccessCode {
    pub fn new(code: impl Into<String>) -> Self {
        Self(code.into().trim().into())
    }

    /// The code itself, for the wire. Keep it out of logs and errors.
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for AccessCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccessCode(<redacted>)")
    }
}

fn default_mqtt_port() -> u16 {
    1883
}
fn default_http_port() -> u16 {
    80
}
fn default_camera_port() -> u16 {
    8080
}
fn default_discovery_port() -> u16 {
    52700
}
fn default_poll_ms() -> u64 {
    3000
}
fn default_request_ms() -> u64 {
    10_000
}

/// The JSON config of one CC2: `{"host": "192.168.1.50", "access_code_file": "/path/to/file"}`.
///
/// Exactly one of `access_code_file` and `access_code_env` names where the code is. An unknown key (including a
/// literal `access_code`) is refused, so a secret cannot be pasted into the config by mistake.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cc2Config {
    /// IP or host name of the printer.
    pub host: String,
    /// The printer's serial number. Looked up over UDP discovery (unicast to `host`) when absent.
    #[serde(default)]
    pub serial: Option<String>,
    /// A file holding only the access code.
    #[serde(default)]
    pub access_code_file: Option<PathBuf>,
    /// The name of an environment variable holding the access code.
    #[serde(default)]
    pub access_code_env: Option<String>,
    #[serde(default = "default_mqtt_port")]
    pub mqtt_port: u16,
    #[serde(default = "default_http_port")]
    pub http_port: u16,
    #[serde(default = "default_discovery_port")]
    pub discovery_port: u16,
    /// Port of the printer's MJPEG camera stream.
    #[serde(default = "default_camera_port")]
    pub camera_port: u16,
    /// How often to ask the printer for its status (ms, at least 500).
    #[serde(default = "default_poll_ms")]
    pub poll_interval_ms: u64,
    /// How long to wait for the answer to one request (ms).
    #[serde(default = "default_request_ms")]
    pub request_timeout_ms: u64,
}

fn bad(msg: impl fmt::Display) -> DeviceError {
    DeviceError::Other(format!("invalid elegoo-cc2 config: {msg}"))
}

/// A serial goes into MQTT topic names, so it must not carry `/`, `+` or `#`.
pub(crate) fn valid_serial(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

impl Cc2Config {
    pub fn from_json(value: serde_json::Value) -> Result<Self, DeviceError> {
        let cfg: Cc2Config = serde_json::from_value(value).map_err(bad)?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<(), DeviceError> {
        let host = self.host.trim();
        if host.is_empty() || host != self.host {
            return Err(bad("`host` is empty or has surrounding whitespace"));
        }
        if host
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '@'))
        {
            return Err(bad("`host` must be a bare IP or host name"));
        }
        if let Some(sn) = &self.serial
            && !valid_serial(sn)
        {
            return Err(bad("`serial` may only hold letters, digits, `-` and `_`"));
        }
        match (&self.access_code_file, &self.access_code_env) {
            (None, None) => Err(bad(
                "set `access_code_file` (or `access_code_env`): the access code is never read from the config itself",
            )),
            (Some(_), Some(_)) => Err(bad(
                "set only one of `access_code_file` and `access_code_env`",
            )),
            _ => Ok(()),
        }?;
        if self.poll_interval_ms < 500 {
            return Err(bad("`poll_interval_ms` must be at least 500"));
        }
        if self.request_timeout_ms == 0 {
            return Err(bad("`request_timeout_ms` must be positive"));
        }
        Ok(())
    }

    /// Read the access code from its file or environment variable. Errors name the file or variable, never the code.
    pub async fn load_access_code(&self) -> Result<AccessCode, DeviceError> {
        let code = if let Some(path) = &self.access_code_file {
            let raw = tokio::fs::read_to_string(path).await.map_err(|e| {
                DeviceError::Other(format!(
                    "cannot read the access code file {}: {}",
                    path.display(),
                    e.kind()
                ))
            })?;
            AccessCode::new(raw)
        } else if let Some(var) = &self.access_code_env {
            let raw = std::env::var(var).map_err(|_| {
                DeviceError::Other(format!(
                    "the environment variable {var} (access_code_env) is not set"
                ))
            })?;
            AccessCode::new(raw)
        } else {
            return Err(bad("no access code source"));
        };
        if code.is_empty() {
            return Err(DeviceError::Other(
                "the access code source is empty".to_string(),
            ));
        }
        Ok(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn minimal_config_gets_defaults() {
        let c =
            Cc2Config::from_json(json!({"host": "192.168.1.50", "access_code_file": "/tmp/code"}))
                .unwrap();
        assert_eq!(
            (c.mqtt_port, c.http_port, c.discovery_port),
            (1883, 80, 52700)
        );
        assert!(c.serial.is_none());
    }

    #[test]
    fn a_literal_access_code_in_the_config_is_refused() {
        let err = Cc2Config::from_json(
            json!({"host": "h", "access_code": "SECRET-123456", "access_code_file": "/x"}),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("access_code"));
        assert!(!err.contains("SECRET-123456"));
    }

    #[test]
    fn config_validation() {
        let base = |extra: serde_json::Value| {
            let mut v = json!({"host": "10.0.0.2", "access_code_file": "/x"});
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            Cc2Config::from_json(v)
        };
        assert!(base(json!({})).is_ok());
        assert!(base(json!({"host": ""})).is_err());
        assert!(base(json!({"host": "a/b"})).is_err());
        assert!(base(json!({"serial": "AB/CD"})).is_err());
        assert!(base(json!({"serial": "AB#"})).is_err());
        assert!(base(json!({"serial": "F012-ab_3"})).is_ok());
        assert!(base(json!({"poll_interval_ms": 10})).is_err());
        assert!(
            base(json!({"access_code_env": "X"})).is_err(),
            "both sources"
        );
        assert!(
            Cc2Config::from_json(json!({"host": "h"})).is_err(),
            "no source"
        );
    }

    #[test]
    fn debug_does_not_show_the_code() {
        let code = AccessCode::new("SECRET-123456\n");
        assert_eq!(format!("{code:?}"), "AccessCode(<redacted>)");
        assert_eq!(code.expose(), "SECRET-123456");
    }

    #[tokio::test]
    async fn loads_the_code_from_a_file_and_trims_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("code");
        std::fs::write(&path, "123456\n").unwrap();
        let cfg = Cc2Config::from_json(json!({"host": "h", "access_code_file": path})).unwrap();
        assert_eq!(cfg.load_access_code().await.unwrap().expose(), "123456");
    }

    #[tokio::test]
    async fn loads_the_code_from_the_named_variable() {
        let var = "PHYSICAL_CC2_TEST_CODE_VAR";
        // SAFETY: a variable name only this test uses.
        unsafe { std::env::set_var(var, " 654321 ") };
        let cfg = Cc2Config::from_json(json!({"host": "h", "access_code_env": var})).unwrap();
        assert_eq!(cfg.load_access_code().await.unwrap().expose(), "654321");
        unsafe { std::env::remove_var(var) };
        let err = cfg.load_access_code().await.unwrap_err().to_string();
        assert!(err.contains(var));
    }

    #[tokio::test]
    async fn missing_or_empty_code_errors_name_the_source_not_the_code() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope");
        let cfg = Cc2Config::from_json(json!({"host": "h", "access_code_file": missing})).unwrap();
        let err = cfg.load_access_code().await.unwrap_err().to_string();
        assert!(err.contains("nope"));

        let empty = dir.path().join("empty");
        std::fs::write(&empty, "  \n").unwrap();
        let cfg = Cc2Config::from_json(json!({"host": "h", "access_code_file": empty})).unwrap();
        assert!(cfg.load_access_code().await.is_err());
    }
}
