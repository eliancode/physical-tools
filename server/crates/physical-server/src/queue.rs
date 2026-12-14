//! `physical-server queue`: the print queue for a person, with no agent in between. In a terminal it prints the
//! whole queue; with `--notify` it shows a desktop notification, for a keyboard shortcut or the app launcher.
//!
//! Read only. It asks the running server for the printers and the queue and changes nothing.

use crate::config::{self, DEFAULT_LISTEN};
use crate::desktop::plain;
use anyhow::Context;
use chrono::{DateTime, Local};
use physical_types::api::v1::{DeviceView, QueueView};
use physical_types::device::PrinterState;
use physical_types::printing::{PrintRequest, PrintRequestState};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A closed notification shows two lines and an open one about eight.
const NOTIFY_LINES: usize = 8;
const NOTIFY_TITLE: usize = 32;

#[derive(Deserialize)]
struct Devices {
    devices: Vec<DeviceView>,
}

/// One printer and the requests that belong to it.
struct Printer {
    name: String,
    state: &'static str,
    /// `42%, 8 min left`, while it has a job.
    progress: Option<String>,
    /// What is on it now. A job started elsewhere has only its file name.
    now: Option<String>,
    queued: Vec<String>,
    review: Vec<String>,
}

/// Show the queue. `true` when the server answered.
pub async fn show(
    url: Option<String>,
    config_path: Option<&Path>,
    notify: bool,
) -> anyhow::Result<bool> {
    let loaded = config::load(config_path).ok();
    let base = url.unwrap_or_else(|| {
        let listen = loaded.as_ref().map_or_else(
            || DEFAULT_LISTEN.to_string(),
            |l| l.config.listen.to_string(),
        );
        format!("http://{listen}")
    });
    let fetched = fetch(base.trim_end_matches('/')).await;
    if !notify {
        print!("{}", report(&printers(&fetched?)));
        return Ok(true);
    }
    // `desktop = false` silences the server's own prompts. This one was asked for.
    let notify_send = loaded
        .and_then(|l| l.config.notify.notify_send.clone())
        .unwrap_or_else(|| PathBuf::from("notify-send"));
    let (ok, (summary, body)) = match &fetched {
        Ok(f) => (true, notification(&printers(f))),
        Err(e) => (
            false,
            ("Print queue unavailable".to_string(), format!("{e:#}")),
        ),
    };
    send(&notify_send, &summary, &body).await?;
    Ok(ok)
}

struct Fetched {
    devices: Vec<DeviceView>,
    queue: QueueView,
}

async fn fetch(base: &str) -> anyhow::Result<Fetched> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .context("cannot create an HTTP client")?;
    let devices: Devices = get(&client, &format!("{base}/v1/devices")).await?;
    let queue = get(&client, &format!("{base}/v1/queue")).await?;
    Ok(Fetched {
        devices: devices.devices,
        queue,
    })
}

async fn get<T: DeserializeOwned>(client: &reqwest::Client, url: &str) -> anyhow::Result<T> {
    async {
        client
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    }
    .await
    .context("No answer from the server. Check: systemctl --user status physical-server")
}

/// Titles and file names come from agents and printers: no escape codes or line breaks reach the screen.
fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn short(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max - 1).collect();
    format!("{}…", cut.trim_end())
}

fn duration(s: u32) -> String {
    let min = s.div_ceil(60);
    if min >= 60 {
        format!("{}h {:02}m", min / 60, min % 60)
    } else {
        format!("{min} min")
    }
}

/// `19:00`, with the day when it is not today.
fn clock(at: DateTime<Local>) -> String {
    let format = if at.date_naive() == Local::now().date_naive() {
        "%H:%M"
    } else {
        "%a %H:%M"
    };
    at.format(format).to_string()
}

fn state_name(state: PrinterState) -> &'static str {
    match state {
        PrinterState::Offline => "offline",
        PrinterState::Idle => "idle",
        PrinterState::Preparing => "preparing",
        PrinterState::Printing => "printing",
        PrinterState::Paused => "paused",
        PrinterState::Finished => "finished",
        PrinterState::Error => "error",
        PrinterState::Busy => "busy",
    }
}

fn printers(f: &Fetched) -> Vec<Printer> {
    let title = |r: &PrintRequest| clean(&r.title);
    let facts = |r: &PrintRequest| {
        format!(
            "{} · {:.0} g {}",
            duration(r.summary.time_s),
            r.summary.weight_g,
            clean(&r.summary.material)
        )
    };
    f.devices
        .iter()
        .map(|d| {
            let id = &d.info.id;
            let status = &d.status;
            let working = matches!(
                status.state,
                PrinterState::Preparing | PrinterState::Printing | PrinterState::Paused
            );
            let progress = working
                .then(|| {
                    let done = status
                        .progress
                        .map(|p| format!("{:.0}%", (p * 100.0).clamp(0.0, 100.0)));
                    let left = status.remaining_s.map(|s| format!("{} left", duration(s)));
                    [done, left].into_iter().flatten().collect::<Vec<_>>()
                })
                .filter(|parts| !parts.is_empty())
                .map(|parts| parts.join(", "));
            let now = f
                .queue
                .active
                .iter()
                .find(|r| r.device_id == *id)
                .map(|r| match r.state {
                    PrintRequestState::Armed => format!("{} (sending)", title(r)),
                    _ => title(r),
                })
                .or_else(|| status.job_file.as_deref().filter(|_| working).map(clean));
            let queued = f
                .queue
                .queue
                .iter()
                .filter(|r| r.device_id == *id)
                .map(|r| {
                    let start = f
                        .queue
                        .scheduled
                        .iter()
                        .find(|s| s.request_id == r.id)
                        .and_then(|s| DateTime::from_timestamp_millis(s.at.0))
                        .map(|t| format!(" · not before {}", clock(t.with_timezone(&Local))))
                        .unwrap_or_default();
                    format!("{}\t{}{start}", title(r), facts(r))
                })
                .collect();
            let review = f
                .queue
                .awaiting_review
                .iter()
                .filter(|r| r.device_id == *id)
                .map(|r| format!("{}\t{}", title(r), facts(r)))
                .collect();
            Printer {
                name: clean(&d.info.name),
                state: state_name(status.state),
                progress,
                now,
                queued,
                review,
            }
        })
        .collect()
}

/// The terminal view: everything, one block per printer.
fn report(printers: &[Printer]) -> String {
    let mut out = String::new();
    if printers.is_empty() {
        out.push_str("No printers configured.\n");
    }
    for (i, p) in printers.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let progress = p
            .progress
            .as_ref()
            .map(|s| format!("  ({s})"))
            .unwrap_or_default();
        out.push_str(&format!("{}: {}{progress}\n", p.name, p.state));
        if let Some(now) = &p.now {
            out.push_str(&format!("  Now     {now}\n"));
        }
        for (n, job) in p.queued.iter().enumerate() {
            out.push_str(&format!("  {:<6}  {}\n", n + 1, job.replace('\t', "  ·  ")));
        }
        for job in &p.review {
            out.push_str(&format!("  Review  {}\n", job.replace('\t', "  ·  ")));
        }
        if p.queued.is_empty() {
            out.push_str("  Nothing queued.\n");
        }
    }
    out
}

/// The notification: the printer in the heading, one short line per print.
fn notification(printers: &[Printer]) -> (String, String) {
    let queued: usize = printers.iter().map(|p| p.queued.len()).sum();
    let count = match queued {
        0 => "nothing queued".to_string(),
        n => format!("{n} queued"),
    };
    let summary = match printers {
        [p] => match &p.progress {
            Some(progress) => format!("{} {progress} · {count}", p.state),
            None => format!("{} · {count}", p.state),
        },
        _ => format!("{} printers · {count}", printers.len()),
    };
    let mut chars = summary.chars();
    let summary = chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default();

    let line = |mark: &str, job: &str| {
        let (title, facts) = job.split_once('\t').unwrap_or((job, ""));
        // Time and, for a scheduled print, when it may start. Weight and material are for the terminal.
        let facts: Vec<&str> = facts
            .split(" · ")
            .enumerate()
            .filter(|(i, f)| *i != 1 && !f.is_empty())
            .map(|(_, f)| f)
            .collect();
        let tail = if facts.is_empty() {
            String::new()
        } else {
            format!(" · {}", facts.join(" · "))
        };
        format!("{mark} {}{tail}", short(title, NOTIFY_TITLE))
    };
    let mut lines = Vec::new();
    for p in printers {
        if printers.len() > 1 {
            let progress = p.progress.as_ref().map(|s| format!(" {s}"));
            lines.push(format!(
                "{}: {}{}",
                p.name,
                p.state,
                progress.unwrap_or_default()
            ));
        }
        if let Some(now) = &p.now {
            lines.push(line("Now:", now));
        }
        for (n, job) in p.queued.iter().enumerate() {
            lines.push(line(&format!("{}.", n + 1), job));
        }
        for job in &p.review {
            lines.push(line("Review:", job));
        }
    }
    if lines.len() > NOTIFY_LINES {
        let more = lines.len() - (NOTIFY_LINES - 1);
        lines.truncate(NOTIFY_LINES - 1);
        lines.push(format!("+{more} more"));
    }
    (summary, lines.join("\n"))
}

/// Show it, in place of the previous one if that is still on screen.
async fn send(notify_send: &Path, summary: &str, body: &str) -> anyhow::Result<()> {
    let last =
        std::env::var_os("XDG_RUNTIME_DIR").map(|d| Path::new(&d).join("physical-tools-queue.id"));
    let mut cmd = tokio::process::Command::new(notify_send);
    cmd.args(["--app-name=Physical tools", "--icon=printer", "--print-id"]);
    if let Some(id) = last
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| s.trim().parse::<u32>().ok())
    {
        cmd.arg(format!("--replace-id={id}"));
    }
    let out = cmd
        .arg("--")
        .args([summary, &plain(body)])
        .output()
        .await
        .with_context(|| format!("could not run {}", notify_send.display()))?;
    anyhow::ensure!(
        out.status.success(),
        "notify-send failed with {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    if let Some(path) = last {
        // Without it the next one only stacks instead of replacing this one.
        let _ = std::fs::write(path, &out.stdout);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use physical_types::Ts;
    use serde_json::json;

    fn request(id: &str, title: &str, state: &str) -> serde_json::Value {
        json!({
            "id": id, "device_id": "cc2", "title": title, "note": "", "model": null,
            "gcode": {"sha256": "a".repeat(64), "size": 1, "name": null, "media_type": null},
            "summary": {"weight_g": 8.8, "time_s": 1034, "layers": 186, "material": "PLA",
                        "nozzle_c": 210.0, "bed_c": 60.0, "preset_family": "elegoo-cc2"},
            "spool_id": null, "state": state, "created": 0, "updated": 0, "reason": null
        })
    }

    fn fetched(state: &str, queue: serde_json::Value) -> Fetched {
        let device = json!({
            "info": {"id": "cc2", "kind": "printer", "driver": "elegoo-cc2", "name": "CC2", "model": "m"},
            "status": {"device_id": "cc2", "state": state, "ts": 0, "progress": 0.42, "layer": null,
                       "total_layers": null, "remaining_s": 480, "nozzle_c": null, "bed_c": null,
                       "job_file": "clips.gcode", "message": null}
        });
        Fetched {
            devices: vec![serde_json::from_value(device).unwrap()],
            queue: serde_json::from_value(queue).unwrap(),
        }
    }

    #[test]
    fn shows_what_prints_what_waits_and_what_needs_review() {
        let f = fetched(
            "printing",
            json!({
                "active": [request("a", "Cable clips", "running")],
                "queue": [request("b", "Volume knob", "approved")],
                "awaiting_review": [request("c", "Desk feet", "awaiting_review")],
            }),
        );
        let p = printers(&f);
        assert_eq!(
            report(&p),
            "CC2: printing  (42%, 8 min left)\n  Now     Cable clips\n  \
             1       Volume knob  ·  18 min · 9 g PLA\n  Review  Desk feet  ·  18 min · 9 g PLA\n"
        );
        let (summary, body) = notification(&p);
        assert_eq!(summary, "Printing 42%, 8 min left · 1 queued");
        assert_eq!(
            body,
            "Now: Cable clips\n1. Volume knob · 18 min\nReview: Desk feet · 18 min"
        );
    }

    #[test]
    fn an_idle_printer_has_no_job_and_says_when_a_print_may_start() {
        let mut f = fetched(
            "idle",
            json!({"queue": [request("b", "Volume knob", "approved")], "awaiting_review": []}),
        );
        let at = Ts(Ts::now().0 + 3 * 86_400_000);
        f.queue
            .scheduled
            .push(physical_types::printing::ScheduledStart {
                device_id: "cc2".to_string().into(),
                request_id: "b".to_string().into(),
                at,
                level_bed: false,
            });
        let p = printers(&f);
        assert_eq!(p[0].now, None);
        assert_eq!(p[0].progress, None);
        let (summary, body) = notification(&p);
        assert_eq!(summary, "Idle · 1 queued");
        assert!(
            body.starts_with("1. Volume knob · 18 min · not before "),
            "{body}"
        );
    }

    #[test]
    fn a_job_started_elsewhere_shows_its_file() {
        let f = fetched("paused", json!({"queue": [], "awaiting_review": []}));
        let p = printers(&f);
        assert_eq!(p[0].now.as_deref(), Some("clips.gcode"));
        assert!(report(&p).contains("Nothing queued."));
    }

    #[test]
    fn a_long_queue_and_hostile_titles_stay_readable() {
        let jobs: Vec<_> = (0..12)
            .map(|i| {
                request(
                    &i.to_string(),
                    "A very long title\x1b[31m\nthat goes on and on <b>",
                    "approved",
                )
            })
            .collect();
        let f = fetched("idle", json!({"queue": jobs, "awaiting_review": []}));
        let p = printers(&f);
        assert!(!report(&p).contains('\x1b'));
        assert_eq!(report(&p).lines().count(), 13);
        let (_, body) = notification(&p);
        assert_eq!(body.lines().count(), NOTIFY_LINES);
        assert!(body.ends_with("+5 more"), "{body}");
        assert!(body.lines().all(|l| l.chars().count() < 50), "{body}");
    }
}
