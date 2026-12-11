//! The short commands: `health`, `doctor` and `print-schema`. Each prints for a person and returns whether it
//! succeeded, which becomes the exit code.

use crate::checks::{self, Level};
use crate::config::{self, DEFAULT_LISTEN};
use anyhow::Context;
use physical_types::api::Health;
use std::path::Path;
use std::time::Duration;

/// Ask a running server for `GET /health` and print a short summary. `true` when it is healthy.
pub async fn health(url: Option<String>, config_path: Option<&Path>) -> anyhow::Result<bool> {
    let url = match url {
        Some(u) => u,
        None => {
            // The listen address of the configured server, so `physical-server health` needs no arguments.
            let listen = config::load(config_path)
                .map(|l| l.config.listen.to_string())
                .unwrap_or_else(|_| DEFAULT_LISTEN.to_string());
            format!("http://{listen}/health")
        }
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .context("cannot create an HTTP client")?;
    let resp = match client.get(&url).send().await {
        Ok(r) => r,
        Err(e) => {
            println!("server   DOWN  {url}");
            println!("         {}", short_reason(&e));
            return Ok(false);
        }
    };
    let status = resp.status();
    let h: Health = match resp.json().await {
        Ok(h) => h,
        Err(_) => {
            println!("server   ERROR {url} answered {status}, which is not a health report");
            return Ok(false);
        }
    };
    print_health(&url, &h);
    Ok(h.ok && status.is_success())
}

fn short_reason(e: &reqwest::Error) -> String {
    if e.is_connect() {
        "connection refused: is the server running? (`systemctl --user status physical-server`)"
            .into()
    } else if e.is_timeout() {
        "no answer within 5 seconds".into()
    } else {
        "request failed".into()
    }
}

fn print_health(url: &str, h: &Health) {
    let verdict = if h.ok { "OK" } else { "FAILING" };
    println!(
        "server   {verdict}  v{}  up {}  {url}",
        h.server_version,
        uptime(h.uptime_s)
    );
    println!("log      event seq {}", h.event_seq);
    println!(
        "queue    print requests waiting for review: {}",
        h.print_requests_waiting
    );
    match h.disk_free_bytes {
        Some(b) => println!("disk     {} free", gib(b)),
        None => println!("disk     free space unknown"),
    }
    if h.devices.is_empty() {
        println!("devices  none configured");
    }
    for d in &h.devices {
        let state = if d.reachable {
            "reachable"
        } else {
            "UNREACHABLE"
        };
        println!("device   {}  {state}", d.name);
    }
    if h.warnings.is_empty() {
        println!("warnings none");
    }
    for w in &h.warnings {
        println!("warning  {w}");
    }
}

fn uptime(s: u64) -> String {
    let (d, h, m) = (s / 86_400, (s % 86_400) / 3600, (s % 3600) / 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m:02}m")
    } else {
        format!("{m}m {:02}s", s % 60)
    }
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

/// Check the config, the data directory and the tools the server shells out to. `true` when nothing is FAIL.
pub fn doctor(config_path: Option<&Path>) -> anyhow::Result<bool> {
    let loaded = match config::load(config_path) {
        Ok(l) => l,
        Err(e) => {
            println!("FAIL  config  {e:#}");
            return Ok(false);
        }
    };
    let cfg = &loaded.config;
    let mut ok = true;
    let line = |level: &str, name: &str, detail: &str| {
        println!("{level:<5} {name:<10} {detail}");
    };

    if loaded.from_file {
        line("ok", "config", &loaded.path.display().to_string());
    } else {
        line(
            "ok",
            "config",
            &format!("no file at {}; defaults", loaded.path.display()),
        );
    }
    line(
        "ok",
        "listen",
        &format!("{} (loopback; never 0.0.0.0)", cfg.listen),
    );
    line(
        "ok",
        "tailscale",
        if cfg.tailscale {
            "tailscale = true: will also bind the tailnet address"
        } else {
            "off"
        },
    );
    match checks::data_dir_writable(&cfg.data_dir) {
        Ok(()) => line(
            "ok",
            "data dir",
            &format!("{} is writable", cfg.data_dir.display()),
        ),
        Err(e) => {
            ok = false;
            line("FAIL", "data dir", &e);
        }
    }
    for c in checks::tools(cfg) {
        let level = match c.level {
            Level::Ok => "ok",
            Level::Warn => "warn",
            Level::Fail => {
                ok = false;
                "FAIL"
            }
        };
        line(level, c.name, &c.detail);
    }
    line(
        "ok",
        "devices",
        &format!(
            "{} configured, {} plugin driver(s)",
            cfg.devices.len(),
            cfg.plugins.len()
        ),
    );
    line("ok", "permissions", &format_permissions(cfg));
    Ok(ok)
}

fn format_permissions(cfg: &config::Config) -> String {
    let p = cfg.permissions();
    let mode = serde_json::to_value(p.mode)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_else(|| format!("{:?}", p.mode));
    if p.extra.is_empty() {
        format!("mode = {mode}")
    } else {
        let extra: Vec<String> = p
            .extra
            .iter()
            .filter_map(|c| {
                serde_json::to_value(c)
                    .ok()
                    .and_then(|v| v.as_str().map(String::from))
            })
            .collect();
        format!("mode = {mode}, extra = {}", extra.join(", "))
    }
}

/// Print the JSON Schema of the client-facing types (for generating the Swift and TypeScript types).
pub fn print_schema() -> anyhow::Result<()> {
    let text = serde_json::to_string_pretty(&physical_api::schema::api_schema())?;
    println!("{text}");
    Ok(())
}
