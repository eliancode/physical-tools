//! [`Cc2Driver`]: creates [`Cc2Printer`]s from a JSON config.

use crate::config::Cc2Config;
use crate::core::Timings;
use crate::mqtt::RumqttConnector;
use crate::printer::{Assembly, Cc2Printer, DRIVER_ID};
use crate::upload::HttpUploader;
use async_trait::async_trait;
use physical_device::{DeviceDriver, PrinterDevice, Result};
use physical_types::DeviceId;
use std::sync::Arc;
use std::time::Duration;

/// The `elegoo-cc2` driver.
#[derive(Clone, Copy, Debug, Default)]
pub struct Cc2Driver;

impl Cc2Driver {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl DeviceDriver for Cc2Driver {
    fn id(&self) -> &str {
        DRIVER_ID
    }

    fn static_profile(&self) -> Option<physical_types::device::PrinterProfile> {
        Some(crate::printer::profile())
    }

    /// Config: `{"host": "192.168.1.50", "serial": "<optional>", "access_code_file": "/path"}` (see
    /// [`Cc2Config`] for the rest).
    ///
    /// Errors: `Other` for a bad config or an unreadable access-code source; `Unreachable` when the printer does
    /// not answer within a few seconds (the registry keeps retrying); `Refused` when it rejects the access code.
    /// After a successful connect, a printer that goes away reports `Offline` and is reconnected automatically.
    async fn connect(
        &self,
        id: DeviceId,
        name: String,
        config: serde_json::Value,
    ) -> Result<Arc<dyn PrinterDevice>> {
        let cfg = Cc2Config::from_json(config)?;
        let code = cfg.load_access_code().await?;
        let timings = Timings {
            request_timeout: Duration::from_millis(cfg.request_timeout_ms),
            poll_interval: Duration::from_millis(cfg.poll_interval_ms),
            // Discovery (when no serial is configured) plus login and registration.
            first_attempt_wait: Duration::from_secs(8),
            ..Timings::default()
        };
        let connector = RumqttConnector {
            host: cfg.host.clone(),
            port: cfg.mqtt_port,
            access_code: code.clone(),
            connect_timeout: Duration::from_secs(5),
        };
        let uploader = HttpUploader::new(cfg.host.clone(), cfg.http_port, code);
        let printer = Cc2Printer::start(Assembly {
            id,
            name,
            host: cfg.host,
            serial: cfg.serial,
            discovery_port: cfg.discovery_port,
            camera_port: cfg.camera_port,
            connector: Arc::new(connector),
            uploader: Arc::new(uploader),
            timings,
        })
        .await?;
        Ok(Arc::new(printer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{FakeCc2, mini_broker};
    use crate::upload::tests::fake_http;
    use bytes::Bytes;
    use physical_device::DeviceError;
    use physical_types::device::PrinterState;
    use serde_json::json;

    const SN: &str = "F012AB";
    const CODE: &str = "SECRET-7731";

    fn code_file(dir: &tempfile::TempDir, code: &str) -> std::path::PathBuf {
        let path = dir.path().join("cc2-code");
        std::fs::write(&path, format!("{code}\n")).unwrap();
        path
    }

    fn closed_port() -> u16 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    }

    async fn connect(config: serde_json::Value) -> Result<Arc<dyn PrinterDevice>> {
        Cc2Driver::new()
            .connect(DeviceId::from("dev_cc2"), "cc2".into(), config)
            .await
    }

    /// The whole driver over a real MQTT session (rumqttc against a local broker) and a local HTTP server.
    #[tokio::test]
    async fn end_to_end_over_real_mqtt_and_http() {
        assert_eq!(Cc2Driver::new().id(), "elegoo-cc2");
        let fake = FakeCc2::new(SN);
        let broker = mini_broker(fake.clone(), CODE).await;
        let http = fake_http(None, 200, 0).await;
        let dir = tempfile::tempdir().unwrap();
        let p = connect(
            json!({"host": "127.0.0.1", "serial": SN, "mqtt_port": broker,
                               "http_port": http.port, "access_code_file": code_file(&dir, CODE)}),
        )
        .await
        .unwrap();
        assert_eq!(p.status().await.unwrap().state, PrinterState::Idle);

        let data = Bytes::from(vec![1u8; 3000]);
        fake.state
            .lock()
            .unwrap()
            .files
            .insert("part.gcode".into(), 3000);
        p.upload("part.gcode", data).await.unwrap();
        assert!(http.seen.lock().unwrap().iter().all(|s| s.token == CODE));
        p.start("part.gcode", Default::default()).await.unwrap();
        assert_eq!(
            fake.requests_for(crate::codes::M_START)[0]["config"]["printer_check"],
            json!(false)
        );
    }

    #[tokio::test]
    async fn an_off_printer_is_unreachable() {
        let dir = tempfile::tempdir().unwrap();
        let err = connect(
            json!({"host": "127.0.0.1", "serial": SN, "mqtt_port": closed_port(),
                                 "access_code_file": code_file(&dir, CODE)}),
        )
        .await
        .err()
        .unwrap();
        assert!(matches!(err, DeviceError::Unreachable(_)), "{err}");
        assert!(!err.to_string().contains(CODE));
    }

    #[tokio::test]
    async fn without_a_serial_a_silent_printer_is_unreachable() {
        let dir = tempfile::tempdir().unwrap();
        let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let err = connect(
            json!({"host": "127.0.0.1", "discovery_port": silent.local_addr().unwrap().port(),
                                 "access_code_file": code_file(&dir, CODE)}),
        )
        .await
        .err()
        .unwrap();
        assert!(matches!(err, DeviceError::Unreachable(_)), "{err}");
        assert!(
            err.to_string().contains("did not answer discovery"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_wrong_code_is_refused_and_the_code_never_shows() {
        let fake = FakeCc2::new(SN);
        let broker = mini_broker(fake, CODE).await;
        let dir = tempfile::tempdir().unwrap();
        let wrong = "WRONG-4410";
        let err = connect(
            json!({"host": "127.0.0.1", "serial": SN, "mqtt_port": broker,
                                 "access_code_file": code_file(&dir, wrong)}),
        )
        .await
        .err()
        .unwrap();
        assert!(matches!(err, DeviceError::Refused(_)), "{err}");
        let shown = format!("{err} {err:?}");
        assert!(!shown.contains(wrong) && !shown.contains(CODE), "{shown}");
    }

    #[tokio::test]
    async fn the_code_is_in_no_debug_output() {
        let fake = FakeCc2::new(SN);
        let broker = mini_broker(fake, CODE).await;
        let dir = tempfile::tempdir().unwrap();
        let config = json!({"host": "127.0.0.1", "serial": SN, "mqtt_port": broker,
                            "access_code_file": code_file(&dir, CODE)});
        let cfg = Cc2Config::from_json(config.clone()).unwrap();
        let code = cfg.load_access_code().await.unwrap();
        let p = connect(config).await.unwrap();
        // A second printer on its own fake (the fake CC2 keeps one registered client), to Debug-print it.
        let broker2 = mini_broker(FakeCc2::new(SN), CODE).await;
        let printer: &Cc2Printer = &Cc2Printer::start(Assembly {
            id: DeviceId::from("dev_x"),
            name: "x".into(),
            host: "127.0.0.1".into(),
            serial: Some(SN.into()),
            discovery_port: 1,
            camera_port: 1,
            connector: Arc::new(RumqttConnector {
                host: "127.0.0.1".into(),
                port: broker2,
                access_code: code.clone(),
                connect_timeout: Duration::from_secs(2),
            }),
            uploader: Arc::new(HttpUploader::new("127.0.0.1".into(), 1, code.clone())),
            timings: Timings::default(),
        })
        .await
        .unwrap();
        let shown = format!(
            "{cfg:?} {code:?} {printer:?} {:?} {:?}",
            p.info(),
            p.status().await.unwrap()
        );
        assert!(!shown.contains(CODE), "{shown}");
    }

    #[tokio::test]
    async fn a_bad_config_is_an_error_before_any_network() {
        for cfg in [
            json!({"host": "127.0.0.1"}),
            json!({"host": "127.0.0.1", "access_code": CODE}),
            json!({"access_code_file": "/x"}),
        ] {
            let err = connect(cfg).await.err().unwrap();
            assert!(matches!(err, DeviceError::Other(_)), "{err}");
            assert!(!err.to_string().contains(CODE), "{err}");
        }
    }
}
