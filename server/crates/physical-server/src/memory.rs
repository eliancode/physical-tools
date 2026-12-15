//! The server's own lines in the memory of the physical world: every print that ends, so "what has been printed" is
//! complete even when no agent was there to write it down. Agents add how it turned out (`record_observation`).
//!
//! It listens to the live event feed. A print that ends while the server is down is not recorded.

use physical_printing::PrintService;
use physical_store::EventStore;
use physical_tools::{Observation, ObservationKind, ObservedBy, WorldLog};
use physical_types::PrintRequestId;
use physical_types::event::Event;
use physical_types::printing::{PrintRequest, PrintRequestState};
use std::sync::Arc;
use tokio::sync::broadcast::error::RecvError;
use tracing::warn;

pub struct PrintLogger {
    world: Arc<WorldLog>,
    printing: Arc<dyn PrintService>,
}

impl PrintLogger {
    pub fn new(world: Arc<WorldLog>, printing: Arc<dyn PrintService>) -> Arc<Self> {
        Arc::new(Self { world, printing })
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
    use physical_api::fakes::FakePrinting;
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
        (
            PrintLogger::new(world.clone(), printing.clone()),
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
}
