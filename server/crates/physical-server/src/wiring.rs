//! The one place where concrete implementations meet the API. Everything the server runs is chosen here.
//!
//! Order matters: the stores first, then devices (which need no store), then the print manager (replays the log),
//! then the tool layer (which needs the print manager), and last the API state.

use crate::config::Config;
use crate::notify::{Notifier, T3Cli};
use physical_api::state::AppState;
use physical_device::{DeviceConfig, DeviceRegistry, PluginConfig};
use physical_device_cc2::Cc2Driver;
use physical_printing::{PrintManager, StockAnalyzer};
use physical_store::Store;
use physical_tools::{
    McpResource, ToolContext, ToolDeps, mcp_router, standard_registry, viewer_resource,
};
use physical_types::StreamId;
use physical_types::event::Event;
use physical_workers::{OrcaConfig, OrcaSlicer};
use std::sync::Arc;
use tracing::info;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The briefing agents get in the MCP `initialize` result.
pub const INSTRUCTIONS: &str = include_str!("../../../instructions.md");

/// What `run` serves: the API, and the MCP endpoint (`/mcp`) T3 Code connects to.
pub struct App {
    pub state: AppState,
    pub mcp: axum::Router,
}

/// What the tools may do and where they may reach, from `config`.
pub fn tool_context(config: &Config) -> ToolContext {
    ToolContext {
        permissions: config.permissions(),
        roots: config.roots(),
    }
}

/// Build the services for a real run from `config`.
pub async fn build_app(config: &Config) -> anyhow::Result<App> {
    // ---- stores ----
    let data_dir = config.data_dir.clone();
    let store = {
        let dir = data_dir.clone();
        tokio::task::spawn_blocking(move || Store::open(dir)).await??
    };
    store
        .events
        .append(
            &StreamId::Server,
            vec![Event::ServerStarted {
                version: VERSION.to_string(),
            }],
        )
        .await?;

    // ---- devices ----
    let registry = Arc::new(DeviceRegistry::new());
    registry.register_driver(Arc::new(Cc2Driver::new()));
    for p in &config.plugins {
        registry.register_plugin(PluginConfig {
            id: p.id.clone(),
            command: p.command.clone(),
            env: p.env.clone(),
            working_dir: p.working_dir.clone(),
            call_timeout_ms: p.call_timeout_ms,
            upload_timeout_ms: p.upload_timeout_ms,
            restart_backoff_ms: p.restart_backoff_ms,
            restart_backoff_max_ms: p.restart_backoff_max_ms,
            inline_upload_max_bytes: p.inline_upload_max_bytes,
        })?;
    }
    let device_configs: Vec<DeviceConfig> = config
        .devices
        .iter()
        .map(|d| DeviceConfig {
            id: d.id.as_str().into(),
            name: d.name.clone(),
            driver: d.driver.clone(),
            config: d.config.clone(),
        })
        .collect();
    let report = registry.load(&device_configs).await;
    info!(?report, "devices loaded");

    // ---- printing: requests, queue, filament ----
    let printing = PrintManager::open(
        store.events.clone(),
        store.blobs.clone(),
        registry.clone(),
        Arc::new(StockAnalyzer),
    )
    .await?;
    // Runs until the process exits: the watchers log printer state changes and expire stale requests.
    std::mem::forget(printing.spawn_watchers());

    // ---- calling the agent back when a print ends ----
    let t3_cli = config.t3_cli();
    let notifier = Notifier::open(
        data_dir.join("print-callbacks.json"),
        Some(t3_cli.clone()),
        Arc::new(T3Cli { path: t3_cli }),
        printing.clone(),
    );
    notifier.spawn(store.events.clone());

    // ---- tools and slicer ----
    let slicer = Arc::new(OrcaSlicer::new(
        store.blobs.clone(),
        OrcaConfig {
            binary: config.slicer.orca_path.clone(),
            work_root: data_dir.join("slicer-work"),
            ..OrcaConfig::default()
        },
    ));
    let tools = Arc::new(standard_registry(ToolDeps {
        blobs: store.blobs.clone(),
        printing: printing.clone(),
        slicer,
        devices: registry.clone(),
        cad: config.cad_worker(),
        callbacks: Some(notifier.clone()),
        feedback_file: data_dir.join("feedback.jsonl"),
    }));
    let resources: Vec<McpResource> = vec![viewer_resource(&format!("http://{}", config.listen))];
    let mcp = mcp_router(
        tools,
        tool_context(config),
        INSTRUCTIONS.to_string(),
        resources,
    );

    let state = AppState::new(
        store.events.clone(),
        store.blobs.clone(),
        registry,
        printing,
        data_dir,
        VERSION,
    );
    let warnings = crate::checks::health_warnings(config);
    Ok(App {
        state: state.with_health_warnings(Arc::new(move || warnings.clone())),
        mcp,
    })
}
