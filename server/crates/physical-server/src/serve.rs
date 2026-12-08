//! `physical-server run`: bind the listeners, serve until SIGINT or SIGTERM, then shut down gracefully.

use crate::checks;
use crate::config;
use crate::demo;
use crate::wiring;
use anyhow::{Context, anyhow};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinSet;
use tracing::{info, warn};

pub async fn run(config_path: Option<&Path>, demo_mode: bool) -> anyhow::Result<()> {
    let loaded = config::load(config_path)?;
    let cfg = loaded.config;
    if loaded.from_file {
        info!(config = %loaded.path.display(), "config loaded");
    } else {
        info!(
            path = %loaded.path.display(),
            "no config file; using the defaults (127.0.0.1 only)"
        );
    }
    checks::data_dir_writable(&cfg.data_dir).map_err(|e| anyhow!("data directory: {e}"))?;

    let (state, mcp) = if demo_mode {
        warn!("demo mode: every service is an in-memory fake");
        let mcp = physical_tools::mcp_router(
            std::sync::Arc::new(physical_tools::ToolRegistry::new()),
            wiring::tool_context(&cfg),
            wiring::INSTRUCTIONS.to_string(),
            vec![],
        );
        (demo::state(&cfg).await?, mcp)
    } else {
        let app = wiring::build_app(&cfg).await?;
        (app.state, app.mcp)
    };
    let shutdown = state.shutdown.clone();

    // Loopback always; the tailnet address only when asked. Never 0.0.0.0 (config refuses it too).
    let mut addrs = vec![cfg.listen];
    if cfg.tailscale {
        let ip = checks::tailscale_ipv4().map_err(|e| anyhow!("tailscale = true: {e}"))?;
        addrs.push(SocketAddr::new(IpAddr::V4(ip), cfg.listen.port()));
    }

    let app = physical_api::router(state).merge(mcp);
    let mut servers = JoinSet::new();
    for addr in addrs {
        let listener = TcpListener::bind(addr)
            .await
            .with_context(|| format!("cannot listen on {addr}"))?;
        info!(%addr, "listening");
        let app = app.clone();
        let stop = shutdown.clone();
        servers.spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(stop.cancelled_owned())
                .await
        });
    }

    let mut term = signal(SignalKind::terminate()).context("cannot listen for SIGTERM")?;
    // Wait for a signal, or for a listener to fail (then shut down and report it).
    let outcome: anyhow::Result<()> = tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            info!("SIGINT received, shutting down");
            Ok(())
        }
        _ = term.recv() => {
            info!("SIGTERM received, shutting down");
            Ok(())
        }
        Some(joined) = servers.join_next() => match joined {
            Ok(Ok(())) => Err(anyhow!("a listener stopped unexpectedly")),
            Ok(Err(e)) => Err(anyhow::Error::new(e).context("a listener failed")),
            Err(e) => Err(anyhow::Error::new(e).context("a listener task panicked")),
        },
    };

    shutdown.cancel();
    while let Some(joined) = servers.join_next().await {
        if let Ok(Err(e)) = joined {
            warn!(error = %e, "listener error during shutdown");
        }
    }
    info!("stopped");
    outcome
}
