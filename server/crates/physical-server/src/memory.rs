//! The server's own lines in the memory of the physical world: every print that ends, so "what has been printed" is
//! complete even when no agent was there to write it down. Agents add how it turned out (`record_observation`).
//!
//! With the opt-in print log on (`[print_log]`), it also writes each print's `print` line there (see `print_log`).
//!
//! It listens to the live event feed. A print that ends while the server is down is not recorded.

use physical_device::DeviceLookup;
use physical_printing::PrintService;
use physical_store::EventStore;
use physical_tools::{
    Observation, ObservationKind, ObservedBy, PrintLog, PrintLogEntry, PrintOutcome, PrintRecord,
    WorldLog,
};
use physical_types::PrintRequestId;
use physical_types::Ts;
use physical_types::event::Event;
use physical_types::printing::{PrintRequest, PrintRequestState};
use std::sync::Arc;
use tokio::sync::broadcast::error::RecvError;
use tracing::warn;

pub struct PrintLogger {
    world: Arc<WorldLog>,
    printing: Arc<dyn PrintService>,
    /// Names the printer on a print line.
    devices: Arc<dyn DeviceLookup>,
    /// `None` when the print log is off.
    print_log: Option<Arc<PrintLog>>,
}

impl PrintLogger {
    pub fn new(
        world: Arc<WorldLog>,
        printing: Arc<dyn PrintService>,
        devices: Arc<dyn DeviceLookup>,
        print_log: Option<Arc<PrintLog>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            world,
            printing,
            devices,
            print_log,
        })
    }

    /// Run until the process exits.
    pub fn spawn(self: &Arc<Self>, events: Arc<dyn EventStore>) {
        let me = self.clone();
        let mut rx = events.subscribe();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(row) => {
                        if let Event::PrintRequestMoved {
                            request_id,
                            to,
                            reason,
                            ..
                        } = row.event
                        {
                            me.moved(&request_id, to, reason).await;
                        }
                    }
                    Err(RecvError::Lagged(n)) => {
                        warn!(
                            "missed {n} events; prints that ended among them are not in the memory"
                        )
                    }
                    Err(RecvError::Closed) => return,
                }
            }
        });
    }

    /// `to` and `reason` come from the event: the log is heard a moment before the print manager shows the new
    /// state. A cancel with a reason stopped a running print; without one, the request only left the queue and
    /// nothing was printed.
    async fn moved(&self, id: &PrintRequestId, to: PrintRequestState, reason: Option<String>) {
        use PrintRequestState::*;
        if !(matches!(to, Done | Failed) || (to == Cancelled && reason.is_some())) {
            return;
        }
        let req = match self.printing.get(id).await {
            Ok(r) => r,
            Err(e) => {
                warn!(request = %id, "a print ended but could not be read for the memory: {e}");
                return;
            }
        };
        let mut obs = Observation::new(
            ObservedBy::Server,
            ObservationKind::Print,
            ended_text(&req, to, reason.as_deref()),
        );
        obs.print_request_id = Some(req.id.clone());
        if let Err(e) = self.world.append(&obs).await {
            warn!(request = %id, "recording the print in the memory failed: {e}");
        }
        if let Some(log) = &self.print_log {
            self.log_print(log, &req, to, reason).await;
        }
    }

    /// The print's line in the print log. What the server cannot look up stays null.
    async fn log_print(
        &self,
        log: &PrintLog,
        req: &PrintRequest,
        to: PrintRequestState,
        reason: Option<String>,
    ) {
        let Some(outcome) = PrintOutcome::of(to) else {
            return;
        };
        let device = self.devices.get(&req.device_id).map(|d| d.info().clone());
        let spool = match &req.spool_id {
            None => None,
            Some(id) => match self.printing.spools().await {
                Ok(spools) => spools.into_iter().find(|s| &s.id == id),
                Err(e) => {
                    warn!(request = %req.id, "the spool of a print could not be read for the print log: {e}");
                    None
                }
            },
        };
        let record = PrintRecord::new(
            req,
            outcome,
            reason,
            device.as_ref(),
            spool.as_ref(),
            Ts::now(),
        );
        if let Err(e) = log.append(&PrintLogEntry::Print(Box::new(record))).await {
            warn!(request = %req.id, "recording the print in the print log failed: {e}");
        }
    }
}

/// One line a person or agent can read at a glance. Only what the server knows: it cannot see the part.
fn ended_text(req: &PrintRequest, to: PrintRequestState, reason: Option<&str>) -> String {
    let what = format!(
        "\"{}\" on {} ({:.0} g {}, ~{} min)",
        req.title,
        req.device_id,
        req.summary.weight_g,
        req.summary.material,
        req.summary.time_s.div_ceil(60)
    );
    let mut text = match to {
        PrintRequestState::Done => {
            format!("Printed {what}. How it turned out is not recorded yet.")
        }
        PrintRequestState::Failed => format!(
            "Print FAILED: {what}: {}",
            reason.unwrap_or("no reason was recorded")
        ),
        _ => format!(
            "Print stopped part-way: {what}: {}",
            reason.unwrap_or("no reason was recorded")
        ),
    };
    if text.chars().count() > 500 {
        text = text.chars().take(499).collect::<String>() + "…";
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use physical_api::fakes::{FakeDevices, FakePrinter, FakePrinting};
    use physical_device::PrinterDevice;
    use physical_types::event::Actor;
    use physical_types::{BlobRef, DeviceId};

    fn setup() -> (
        Arc<PrintLogger>,
        Arc<WorldLog>,
        Arc<FakePrinting>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let world = Arc::new(WorldLog::new(dir.path().join("observations.jsonl")));
        let printing = Arc::new(FakePrinting::default());
        let devices = Arc::new(FakeDevices::default());
        (
            PrintLogger::new(world.clone(), printing.clone(), devices, None),
            world,
            printing,
            dir,
        )
    }

    fn request(printing: &FakePrinting, title: &str) -> PrintRequestId {
        let blob = BlobRef {
            sha256: "a".repeat(64),
            size: 1,
            name: None,
            media_type: None,
        };
        printing
            .seed_request(&DeviceId::from("cc2"), title, blob)
            .id
    }

    #[tokio::test]
    async fn prints_that_ran_are_recorded_and_queue_drops_are_not() {
        let (logger, world, printing, _dir) = setup();
        let egg = request(&printing, "Egg");
        let hook = request(&printing, "Hook");
        let dropped = request(&printing, "Dropped");
        printing.cancel(&dropped, Actor::Person).await.unwrap();

        logger.moved(&egg, PrintRequestState::Done, None).await;
        logger
            .moved(&hook, PrintRequestState::Failed, Some("nozzle clog".into()))
            .await;
        logger
            .moved(&dropped, PrintRequestState::Cancelled, None)
            .await;
        logger.moved(&egg, PrintRequestState::Approved, None).await;

        let all = world.read().await.unwrap();
        assert_eq!(all.len(), 2, "{all:?}");
        assert_eq!(all[0].by, ObservedBy::Server);
        assert_eq!(all[0].kind, ObservationKind::Print);
        assert!(all[0].project.is_none());
        assert_eq!(all[0].print_request_id.as_ref(), Some(&egg));
        assert!(
            all[0].text.starts_with("Printed \"Egg\" on cc2"),
            "{}",
            all[0].text
        );
        assert!(
            all[1].text.starts_with("Print FAILED: \"Hook\"")
                && all[1].text.ends_with("nozzle clog"),
            "{}",
            all[1].text
        );
    }

    #[tokio::test]
    async fn a_stopped_print_says_so() {
        let (logger, world, printing, _dir) = setup();
        let egg = request(&printing, "Egg");
        logger
            .moved(
                &egg,
                PrintRequestState::Cancelled,
                Some("stopped by the person".into()),
            )
            .await;
        let all = world.read().await.unwrap();
        assert!(
            all[0].text.starts_with("Print stopped part-way"),
            "{}",
            all[0].text
        );
    }

    /// The print log on, with one printer the fakes know: `cc2`, named "Centauri Carbon 2".
    fn setup_with_print_log() -> (
        Arc<PrintLogger>,
        Arc<FakePrinting>,
        Arc<PrintLog>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let world = Arc::new(WorldLog::new(dir.path().join("observations.jsonl")));
        let printing = Arc::new(FakePrinting::default());
        let printer: Arc<dyn PrinterDevice> = FakePrinter::new("cc2", "Centauri Carbon 2");
        let devices = Arc::new(FakeDevices::new(vec![printer]));
        let log = Arc::new(PrintLog::new(dir.path().join("print-log.jsonl")));
        (
            PrintLogger::new(world, printing.clone(), devices, Some(log.clone())),
            printing,
            log,
            dir,
        )
    }

    #[tokio::test]
    async fn a_print_that_ends_is_logged_with_its_metadata_when_the_log_is_on() {
        let (logger, printing, log, _dir) = setup_with_print_log();
        let egg = request(&printing, "Egg");
        let hook = request(&printing, "Hook");
        logger.moved(&egg, PrintRequestState::Done, None).await;
        logger
            .moved(&hook, PrintRequestState::Failed, Some("nozzle clog".into()))
            .await;

        let lines = log.read().await.unwrap();
        assert_eq!(lines.len(), 2);
        let PrintLogEntry::Print(done) = &lines[0] else {
            panic!("a print line, got {:?}", lines[0]);
        };
        assert_eq!(done.request_id, egg.to_string());
        assert_eq!(done.title, "Egg");
        assert_eq!(done.outcome, PrintOutcome::Done);
        assert!(done.reason.is_none());
        assert_eq!(done.printer.device_id, "cc2");
        assert_eq!(done.printer.name.as_deref(), Some("Centauri Carbon 2"));
        assert_eq!(done.printer.model.as_deref(), Some("Fake Printer"));
        assert_eq!(done.filament.material, "PLA");
        assert!(done.filament.spool_id.is_none() && done.filament.color.is_none());
        assert_eq!(done.preset.family, "fake");
        assert!(done.settings_changed.is_empty());
        assert_eq!(done.weight_g, 12.5);
        assert_eq!(done.print_time_s.estimated, 1800);
        assert!(done.print_time_s.actual.is_none());
        assert!(done.size_mm.is_none());

        let PrintLogEntry::Print(failed) = &lines[1] else {
            panic!("a print line, got {:?}", lines[1]);
        };
        assert_eq!(failed.outcome, PrintOutcome::Failed);
        assert_eq!(failed.reason.as_deref(), Some("nozzle clog"));
    }

    #[tokio::test]
    async fn nothing_is_written_to_the_print_log_when_it_is_off() {
        let (logger, world, printing, dir) = setup();
        let egg = request(&printing, "Egg");
        logger.moved(&egg, PrintRequestState::Done, None).await;
        assert_eq!(
            world.read().await.unwrap().len(),
            1,
            "the memory still gets it"
        );
        assert!(!dir.path().join("print-log.jsonl").exists());
    }
}
