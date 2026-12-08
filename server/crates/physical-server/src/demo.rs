//! `physical-server run --demo`: every service is an in-memory fake, so the API can be exercised (`curl /health`,
//! the WebSocket, the print review flow) without hardware. Nothing is stored. The MCP endpoint has no tools here.

use crate::config::Config;
use crate::wiring::VERSION;
use physical_api::fakes::{FakeEventStore, Fakes};
use physical_api::state::AppState;
use physical_store::EventStore;
use physical_types::StreamId;
use physical_types::event::Event;
use std::sync::Arc;

pub async fn state(config: &Config) -> anyhow::Result<AppState> {
    let fakes = Fakes::new(FakeEventStore::default());
    fakes
        .events
        .append(
            &StreamId::Server,
            vec![Event::ServerStarted {
                version: VERSION.to_string(),
            }],
        )
        .await?;
    let state = fakes.state(config.data_dir.clone(), VERSION);
    Ok(state.with_health_warnings(Arc::new(|| {
        vec!["demo mode: everything is in memory and is gone when the server stops".to_string()]
    })))
}
