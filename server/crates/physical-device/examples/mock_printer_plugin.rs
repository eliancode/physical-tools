//! A tiny example plugin: a pretend printer speaking the JSON-lines device protocol on stdin/stdout.
//! See `physical-tools/server/docs/device-plugin-protocol.md`.
//!
//! Build and run it by hand:
//!
//! ```text
//! cargo build -p physical-device --example mock_printer_plugin
//! echo '{"id":1,"method":"info","params":{"config":{}}}' | target/debug/examples/mock_printer_plugin
//! ```
//!
//! It also has two test hooks, switched on in the device config it receives in `info`:
//! `{"crash_on_upload": "boom.gcode"}` exits when that file is uploaded, and `{"hang_on_upload": "hang.gcode"}`
//! never answers that upload. The crate's tests use them to check crash and timeout handling.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, Write};

struct Printer {
    state: &'static str,
    job_file: Option<String>,
    files: HashMap<String, u64>,
    last_upload: Option<String>,
    crash_on: Option<String>,
    hang_on: Option<String>,
}

impl Printer {
    fn status(&self) -> Value {
        let mut message = format!("pid={}", std::process::id());
        if let Some(upload) = &self.last_upload {
            message.push(' ');
            message.push_str(upload);
        }
        json!({
            "state": self.state,
            "progress": if self.job_file.is_some() { Some(0.0) } else { None },
            "job_file": self.job_file,
            "nozzle_c": 25.0,
            "bed_c": 25.0,
            "message": message,
        })
    }
}

fn send(out: &mut impl Write, value: Value) {
    // A closed stdout means the server is gone: nothing left to do.
    if writeln!(out, "{value}").and_then(|_| out.flush()).is_err() {
        std::process::exit(0);
    }
}

fn ok(out: &mut impl Write, id: &Value, result: Value) {
    send(out, json!({"id": id, "ok": true, "result": result}));
}

fn err(out: &mut impl Write, id: &Value, kind: &str, message: &str) {
    send(
        out,
        json!({"id": id, "ok": false, "error": {"kind": kind, "message": message}}),
    );
}

/// Length of the bytes a standard base64 string decodes to.
fn base64_len(s: &str) -> u64 {
    let padding = s.bytes().rev().take_while(|b| *b == b'=').count() as u64;
    (s.len() as u64 / 4) * 3 - padding
}

fn main() {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    let mut printer = Printer {
        state: "idle",
        job_file: None,
        files: HashMap::new(),
        last_upload: None,
        crash_on: None,
        hang_on: None,
    };

    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            eprintln!("bad request line: {line}");
            continue;
        };
        let id = request["id"].clone();
        let params = &request["params"];
        match request["method"].as_str().unwrap_or("") {
            "info" => {
                let config = &params["config"];
                printer.crash_on = config["crash_on_upload"].as_str().map(String::from);
                printer.hang_on = config["hang_on_upload"].as_str().map(String::from);
                ok(
                    &mut out,
                    &id,
                    json!({"model": "Mock Printer", "protocol": 1}),
                );
            }
            "profile" => ok(
                &mut out,
                &id,
                json!({
                    "bed_mm": [180.0, 180.0, 150.0],
                    "nozzle_mm": 0.4,
                    "preset_family": "mock",
                    "materials": ["PLA"],
                }),
            ),
            "status" => ok(&mut out, &id, printer.status()),
            "upload" => {
                let name = params["file_name"].as_str().unwrap_or("").to_string();
                if printer.crash_on.as_deref() == Some(name.as_str()) {
                    std::process::exit(3);
                }
                if printer.hang_on.as_deref() == Some(name.as_str()) {
                    // never answer; the server's timeout must save it
                    std::thread::sleep(std::time::Duration::from_secs(3600));
                }
                let expected = params["size"].as_u64().unwrap_or(0);
                let (via, got) = if let Some(path) = params["path"].as_str() {
                    match std::fs::metadata(path) {
                        Ok(m) => ("path", m.len()),
                        Err(e) => {
                            err(&mut out, &id, "other", &format!("cannot read {path}: {e}"));
                            continue;
                        }
                    }
                } else if let Some(data) = params["data_b64"].as_str() {
                    ("inline", base64_len(data))
                } else {
                    err(
                        &mut out,
                        &id,
                        "other",
                        "upload has neither path nor data_b64",
                    );
                    continue;
                };
                if got != expected {
                    err(
                        &mut out,
                        &id,
                        "other",
                        &format!("size mismatch: {got} != {expected}"),
                    );
                    continue;
                }
                printer.files.insert(name.clone(), got);
                printer.last_upload = Some(format!("uploaded {name} via {via} ({got} bytes)"));
                ok(&mut out, &id, json!({}));
            }
            "start" => {
                let name = params["file_name"].as_str().unwrap_or("").to_string();
                if !printer.files.contains_key(&name) {
                    err(
                        &mut out,
                        &id,
                        "refused",
                        &format!("{name} was not uploaded"),
                    );
                } else if printer.state != "idle" && printer.state != "finished" {
                    err(&mut out, &id, "refused", "printer is busy");
                } else {
                    printer.state = "printing";
                    printer.job_file = Some(name);
                    ok(&mut out, &id, json!({}));
                    send(
                        &mut out,
                        json!({"event": "status", "status": printer.status()}),
                    );
                }
            }
            "pause" | "resume" | "stop" => {
                let method = request["method"].as_str().unwrap_or("");
                let next = match (method, printer.state) {
                    ("pause", "printing") => Some("paused"),
                    ("resume", "paused") => Some("printing"),
                    ("stop", "printing" | "paused") => Some("idle"),
                    _ => None,
                };
                match next {
                    Some(state) => {
                        printer.state = state;
                        if state == "idle" {
                            printer.job_file = None;
                        }
                        ok(&mut out, &id, json!({}));
                        send(
                            &mut out,
                            json!({"event": "status", "status": printer.status()}),
                        );
                    }
                    None => err(
                        &mut out,
                        &id,
                        "refused",
                        &format!("cannot {method} while {}", printer.state),
                    ),
                }
            }
            other => err(
                &mut out,
                &id,
                "unsupported",
                &format!("unknown method {other}"),
            ),
        }
    }
}
