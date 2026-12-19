//! The only door an agent gets to the print manager.
//!
//! `PrintService` carries the person-only calls (`start_next`, `reorder`, ...). An agent tool must never hold
//! one, so the tool layer is given an [`AgentPrintPort`] instead: it can file a request, look at one, look at
//! the queue, and take a waiting request out of it. There is no method here that arms or starts anything, so no tool built on it can.

use crate::{NewPrintRequest, PrintManager, PrintService, Result};
use physical_types::PrintRequestId;
use physical_types::api::v1::QueueView;
use physical_types::event::Actor;
use physical_types::printing::PrintRequest;
use std::sync::Arc;

#[derive(Clone)]
pub struct AgentPrintPort {
    inner: Arc<PrintManager>,
}

impl AgentPrintPort {
    pub fn new(manager: Arc<PrintManager>) -> Self {
        Self { inner: manager }
    }

    /// File a request into the queue, for a person to start.
    pub async fn file_request(&self, new: NewPrintRequest) -> Result<PrintRequest> {
        self.inner.file_request(new).await
    }

    pub async fn get(&self, id: &PrintRequestId) -> Result<PrintRequest> {
        self.inner.get(id).await
    }

    pub async fn queue(&self) -> Result<QueueView> {
        self.inner.queue().await
    }

    /// Take a request out of the queue. Refused once a person has started it.
    pub async fn withdraw(&self, id: &PrintRequestId) -> Result<PrintRequest> {
        self.inner.remove_from_queue(id, Actor::Agent).await
    }
}

impl From<Arc<PrintManager>> for AgentPrintPort {
    fn from(m: Arc<PrintManager>) -> Self {
        Self::new(m)
    }
}
