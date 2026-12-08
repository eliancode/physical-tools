//! The set of known drivers and connected devices.

use crate::plugin::{PluginConfig, PluginDriver};
use crate::reconnect::{DEFAULT_RETRY_INTERVAL, ReconnectingDevice};
use crate::{DeviceDriver, DeviceError, DeviceLookup, PrinterDevice, Result};
use physical_types::DeviceId;
use physical_types::device::DeviceInfo;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

/// One device in the server's config (`[[devices]]` in the TOML):
///
/// ```toml
/// [[devices]]
/// id = "dev_cc2"
/// name = "Centauri Carbon 2"
/// driver = "elegoo-cc2"
/// [devices.config]
/// host = "192.168.1.50"
/// ```
#[derive(Clone, Debug, Deserialize)]
pub struct DeviceConfig {
    /// Stable across restarts, so the event log keeps pointing at the same printer.
    pub id: DeviceId,
    /// Shown to people; defaults to the id.
    #[serde(default)]
    pub name: Option<String>,
    /// The driver's id: `elegoo-cc2`, `fake`, or a plugin's id.
    pub driver: String,
    /// Handed to the driver as is.
    #[serde(default)]
    pub config: serde_json::Value,
}

impl DeviceConfig {
    fn display_name(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.id.to_string())
    }
}

/// What [`DeviceRegistry::load`] did with each configured device.
#[derive(Debug, Default)]
pub struct LoadReport {
    /// Connected right away.
    pub online: Vec<DeviceInfo>,
    /// Registered as offline; they are retried in the background. With the reason the first attempt failed.
    pub offline: Vec<(DeviceId, String)>,
    /// Not registered at all because the config itself is wrong (unknown driver, duplicate id).
    pub rejected: Vec<(DeviceId, DeviceError)>,
}

impl LoadReport {
    /// Every configured device is registered (some may be offline).
    pub fn all_registered(&self) -> bool {
        self.rejected.is_empty()
    }
}

#[derive(Default)]
struct State {
    drivers: HashMap<String, Arc<dyn DeviceDriver>>,
    /// In registration order, so listings are stable.
    devices: Vec<Arc<dyn PrinterDevice>>,
}

/// Holds the drivers and the connected devices. Share it as `Arc<DeviceRegistry>`; everything takes `&self`.
pub struct DeviceRegistry {
    retry_interval: Duration,
    state: RwLock<State>,
}

impl Default for DeviceRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceRegistry {
    pub fn new() -> Self {
        Self::with_retry_interval(DEFAULT_RETRY_INTERVAL)
    }

    /// How often offline devices are retried (15 s by default; tests use milliseconds).
    pub fn with_retry_interval(retry_interval: Duration) -> Self {
        Self {
            retry_interval,
            state: RwLock::new(State::default()),
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(|p| p.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, State> {
        self.state.write().unwrap_or_else(|p| p.into_inner())
    }

    /// Makes a driver available under its `id()`. A driver with the same id is replaced (devices it already
    /// connected keep running).
    pub fn register_driver(&self, driver: Arc<dyn DeviceDriver>) {
        let id = driver.id().to_string();
        if self.write().drivers.insert(id.clone(), driver).is_some() {
            tracing::warn!(driver = %id, "driver registered twice; the later one wins");
        }
    }

    /// Registers a plugin as a driver under `config.id`.
    pub fn register_plugin(&self, config: PluginConfig) -> Result<()> {
        self.register_driver(Arc::new(PluginDriver::new(config)?));
        Ok(())
    }

    pub fn driver_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.read().drivers.keys().cloned().collect();
        ids.sort();
        ids
    }

    fn driver(&self, driver_id: &str) -> Result<Arc<dyn DeviceDriver>> {
        self.read().drivers.get(driver_id).cloned().ok_or_else(|| {
            DeviceError::Unsupported(format!("no driver named `{driver_id}` is registered"))
        })
    }

    fn contains(&self, id: &DeviceId) -> bool {
        self.read().devices.iter().any(|d| d.info().id == *id)
    }

    fn insert(&self, device: Arc<dyn PrinterDevice>) -> Result<DeviceInfo> {
        let mut state = self.write();
        let id = device.info().id.clone();
        if state.devices.iter().any(|d| d.info().id == id) {
            return Err(DeviceError::Refused(format!("device {id} already exists")));
        }
        let info = device.info().clone();
        state.devices.push(device);
        Ok(info)
    }

    /// Connects a new device through `driver_id` under a fresh id. Fails if the driver cannot connect now
    /// (an interactive "add printer" should tell the person). Use [`load`](Self::load) for config at startup.
    pub async fn add_device(
        &self,
        driver_id: &str,
        name: &str,
        config: serde_json::Value,
    ) -> Result<DeviceInfo> {
        self.add_device_with_id(DeviceId::new(), driver_id, name, config)
            .await
    }

    /// Like [`add_device`](Self::add_device) with a chosen id.
    pub async fn add_device_with_id(
        &self,
        id: DeviceId,
        driver_id: &str,
        name: &str,
        config: serde_json::Value,
    ) -> Result<DeviceInfo> {
        let driver = self.driver(driver_id)?;
        if self.contains(&id) {
            return Err(DeviceError::Refused(format!("device {id} already exists")));
        }
        let device = driver
            .connect(id, name.to_string(), normalize(config))
            .await?;
        self.insert(device)
    }

    /// Removes a device (dropping it stops its background work). `false` if there was no such device.
    pub fn remove_device(&self, id: &DeviceId) -> bool {
        let mut state = self.write();
        let before = state.devices.len();
        state.devices.retain(|d| d.info().id != *id);
        state.devices.len() != before
    }

    /// Connects every configured device. A device that cannot be reached does **not** stop the server: it
    /// is registered as `Offline` (see [`ReconnectingDevice`]) and retried in the background until it
    /// connects. Only a config that cannot work at all (unknown driver, duplicate id) is rejected, and the
    /// rest still load.
    pub async fn load(&self, configs: &[DeviceConfig]) -> LoadReport {
        let mut report = LoadReport::default();
        for cfg in configs {
            let name = cfg.display_name();
            let driver = match self.driver(&cfg.driver) {
                Ok(d) => d,
                Err(e) => {
                    tracing::error!(device = %cfg.id, error = %e, "device config rejected");
                    report.rejected.push((cfg.id.clone(), e));
                    continue;
                }
            };
            if self.contains(&cfg.id) {
                let e = DeviceError::Refused(format!("device {} is listed twice", cfg.id));
                tracing::error!(device = %cfg.id, error = %e, "device config rejected");
                report.rejected.push((cfg.id.clone(), e));
                continue;
            }
            let config = normalize(cfg.config.clone());
            match driver
                .connect(cfg.id.clone(), name.clone(), config.clone())
                .await
            {
                Ok(device) => match self.insert(device) {
                    Ok(info) => report.online.push(info),
                    Err(e) => report.rejected.push((cfg.id.clone(), e)),
                },
                Err(e) => {
                    tracing::warn!(device = %cfg.id, error = %e, "device unreachable at startup; will keep retrying");
                    let device = ReconnectingDevice::new(
                        driver,
                        cfg.id.clone(),
                        name,
                        config,
                        &e,
                        self.retry_interval,
                    );
                    match self.insert(device) {
                        Ok(_) => report.offline.push((cfg.id.clone(), e.to_string())),
                        Err(e) => report.rejected.push((cfg.id.clone(), e)),
                    }
                }
            }
        }
        report
    }

    /// Info for every device, in registration order.
    pub fn infos(&self) -> Vec<DeviceInfo> {
        self.read()
            .devices
            .iter()
            .map(|d| d.info().clone())
            .collect()
    }
}

/// `null` (no `[devices.config]` table) means an empty object, so drivers can always read fields.
fn normalize(config: serde_json::Value) -> serde_json::Value {
    if config.is_null() {
        serde_json::json!({})
    } else {
        config
    }
}

impl DeviceLookup for DeviceRegistry {
    fn get(&self, id: &DeviceId) -> Option<Arc<dyn PrinterDevice>> {
        self.read()
            .devices
            .iter()
            .find(|d| d.info().id == *id)
            .cloned()
    }

    fn list(&self) -> Vec<Arc<dyn PrinterDevice>> {
        self.read().devices.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{FakeDriver, FakePrinter};
    use physical_types::device::PrinterState;
    use std::time::Instant;
    use tokio::time::sleep;

    fn registry() -> (DeviceRegistry, Arc<FakeDriver>) {
        let registry = DeviceRegistry::with_retry_interval(Duration::from_millis(15));
        let driver = FakeDriver::new();
        registry.register_driver(driver.clone());
        (registry, driver)
    }

    async fn eventually<F: FnMut() -> bool>(what: &str, mut check: F) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if check() {
                return;
            }
            sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for: {what}");
    }

    #[tokio::test]
    async fn add_get_list_remove() {
        let (registry, driver) = registry();
        assert!(registry.list().is_empty());
        let a = registry
            .add_device("fake", "Alpha", serde_json::json!({}))
            .await
            .unwrap();
        let b = registry
            .add_device("fake", "Beta", serde_json::Value::Null)
            .await
            .unwrap();
        assert_ne!(a.id, b.id);
        assert_eq!(a.driver, "fake");
        assert_eq!(a.name, "Alpha");

        assert_eq!(registry.get(&a.id).unwrap().info().name, "Alpha");
        assert!(registry.get(&"dev_nope".into()).is_none());
        let names: Vec<_> = registry
            .list()
            .iter()
            .map(|d| d.info().name.clone())
            .collect();
        assert_eq!(names, ["Alpha", "Beta"], "registration order");
        assert_eq!(registry.infos().len(), 2);
        assert_eq!(registry.driver_ids(), ["fake"]);

        // the concrete printer is reachable through the driver
        assert!(driver.printer(&a.id).is_some());

        assert!(registry.remove_device(&a.id));
        assert!(!registry.remove_device(&a.id));
        assert!(registry.get(&a.id).is_none());
        assert_eq!(registry.list().len(), 1);
    }

    #[tokio::test]
    async fn add_device_errors() {
        let (registry, driver) = registry();
        let err = registry
            .add_device("nope", "X", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, DeviceError::Unsupported(_)), "{err:?}");

        driver.set_reachable(false);
        let err = registry
            .add_device("fake", "X", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, DeviceError::Unreachable(_)), "{err:?}");
        assert!(registry.list().is_empty(), "a failed add registers nothing");

        driver.set_reachable(true);
        registry
            .add_device_with_id("dev_x".into(), "fake", "X", serde_json::json!({}))
            .await
            .unwrap();
        let err = registry
            .add_device_with_id("dev_x".into(), "fake", "X2", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, DeviceError::Refused(_)), "{err:?}");
    }

    #[tokio::test]
    async fn unreachable_device_is_offline_then_connects() {
        let (registry, driver) = registry();
        driver.set_reachable(false);
        let configs = [
            DeviceConfig {
                id: "dev_a".into(),
                name: Some("Printer A".into()),
                driver: "fake".into(),
                config: serde_json::Value::Null,
            },
            DeviceConfig {
                id: "dev_b".into(),
                name: None,
                driver: "fake".into(),
                config: serde_json::json!({"model": "Odd One"}),
            },
        ];
        let report = registry.load(&configs).await;
        assert!(report.all_registered());
        assert_eq!(report.offline.len(), 2);
        assert!(report.online.is_empty());

        let dev = registry
            .get(&"dev_a".into())
            .expect("registered although offline");
        assert_eq!(dev.info().name, "Printer A");
        let mut updates = dev.subscribe();
        let status = dev.status().await.unwrap();
        assert_eq!(status.state, PrinterState::Offline);
        assert!(status.message.unwrap().contains("switched off"));
        assert!(matches!(
            dev.upload("a.gcode", bytes::Bytes::new()).await,
            Err(DeviceError::Unreachable(_))
        ));
        assert!(matches!(dev.stop().await, Err(DeviceError::Unreachable(_))));
        let attempts = driver.connect_attempts();
        eventually("retries happen", || {
            driver.connect_attempts() > attempts + 2
        })
        .await;
        assert_eq!(
            registry.get(&"dev_b".into()).unwrap().info().name,
            "dev_b",
            "name defaults to the id"
        );

        // switch the printers on: both come online by themselves
        driver.set_reachable(true);
        eventually("device a online", || {
            driver.printer(&"dev_a".into()).is_some()
        })
        .await;
        let mut online = false;
        for _ in 0..200 {
            if dev.status().await.unwrap().state == PrinterState::Idle {
                online = true;
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
        assert!(online, "device did not come online");
        // real info replaces the placeholder, and commands go through
        assert_eq!(dev.info().model, "Fake Printer");
        dev.upload("a.gcode", bytes::Bytes::from_static(b"G28"))
            .await
            .unwrap();
        assert_eq!(
            driver.printer(&"dev_a".into()).unwrap().uploaded_files(),
            ["a.gcode"]
        );
        eventually("device b model", || {
            registry.get(&"dev_b".into()).unwrap().info().model == "Odd One"
        })
        .await;

        // subscribers from before the connection get the real device's updates
        let first = tokio::time::timeout(Duration::from_secs(5), updates.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.state, PrinterState::Idle);
        let printer: Arc<FakePrinter> = driver.printer(&"dev_a".into()).unwrap();
        printer.fail("jam");
        let next = tokio::time::timeout(Duration::from_secs(5), updates.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.state, PrinterState::Error);
    }

    #[tokio::test]
    async fn removing_an_offline_device_stops_its_retries() {
        let (registry, driver) = registry();
        driver.set_reachable(false);
        registry
            .load(&[DeviceConfig {
                id: "dev_a".into(),
                name: None,
                driver: "fake".into(),
                config: serde_json::Value::Null,
            }])
            .await;
        eventually("some retries", || driver.connect_attempts() > 3).await;
        assert!(registry.remove_device(&"dev_a".into()));
        sleep(Duration::from_millis(50)).await;
        let settled = driver.connect_attempts();
        sleep(Duration::from_millis(100)).await;
        assert_eq!(
            driver.connect_attempts(),
            settled,
            "no retries after removal"
        );
    }

    #[tokio::test]
    async fn load_rejects_bad_config_but_keeps_going() {
        let (registry, _driver) = registry();
        let mk = |id: &str, driver: &str| DeviceConfig {
            id: id.into(),
            name: None,
            driver: driver.into(),
            config: serde_json::Value::Null,
        };
        let report = registry
            .load(&[
                mk("dev_1", "fake"),
                mk("dev_2", "no-such-driver"),
                mk("dev_1", "fake"),
                mk("dev_3", "fake"),
            ])
            .await;
        assert_eq!(report.online.len(), 2);
        assert_eq!(report.rejected.len(), 2);
        assert!(!report.all_registered());
        assert_eq!(registry.list().len(), 2);
    }

    #[test]
    fn device_config_reads_from_toml() {
        #[derive(Deserialize)]
        struct File {
            devices: Vec<DeviceConfig>,
            plugins: Vec<crate::PluginConfig>,
        }
        let file: File = toml::from_str(
            r#"
            [[plugins]]
            id = "acme"
            command = ["/opt/acme", "--x"]
            call_timeout_ms = 2000

            [[devices]]
            id = "dev_cc2"
            name = "Centauri Carbon 2"
            driver = "elegoo-cc2"
            [devices.config]
            host = "192.168.1.50"
            port = 1883

            [[devices]]
            id = "dev_shelf"
            driver = "acme"
            "#,
        )
        .unwrap();
        assert_eq!(file.devices.len(), 2);
        assert_eq!(file.devices[0].id.as_str(), "dev_cc2");
        assert_eq!(file.devices[0].config["host"], "192.168.1.50");
        assert_eq!(file.devices[0].config["port"], 1883);
        assert!(file.devices[1].config.is_null());
        assert_eq!(file.plugins[0].command, ["/opt/acme", "--x"]);
        assert_eq!(file.plugins[0].call_timeout_ms, 2000);
        assert_eq!(file.plugins[0].upload_timeout_ms, 300_000);
    }
}
