//! OrcaSlicer behind the `Slicer` trait: the Orca CLI run as a supervised child, with the printer's embedded presets.
//!
//! A slice is two CLI passes in a work directory of its own, as the old harness ran them (2026-11-29): first
//! `--assemble` the model with the machine, process and filament settings into `project.3mf`, then `--slice 0` that
//! project, which writes `plate_1.gcode`.
//! The CLI never writes the preview picture into that G-code, so it is added here (see `thumbnail`).
//! Each pass has the config's timeout; a pass that outlives it is killed with its whole process group. The G-code is
//! read back, checked for the stability alert Orca gives when supports are off, and stored in the blob store.
//!
//! The binary is found, in order, at the configured path, an `OrcaSlicer*.AppImage` in `~/Applications`, or
//! `orca-slicer` on `PATH`. Nothing else is tried: a configured path that does not exist is an error, not a fallback.

use crate::presets::{self, SlicePlan};
use crate::process::{command, kill_group, spawn_failure};
use crate::thumbnail;
use crate::{PresetFamily, Result, SliceRequest, SliceResult, Slicer, WorkerError};
use async_trait::async_trait;
use bytes::Bytes;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use physical_store::BlobStore;

const INSTALL_HINT: &str = "install OrcaSlicer 2.5.2 or later: put its AppImage in ~/Applications, or set the \
                            path to the binary in the server config (`slicer.orca_path`), or put `orca-slicer` on PATH";
/// Orca's warnings that mean a part collapses or floats without support (the old harness's STABILITY_ALERTS).
const STABILITY_ALERTS: &[&str] = &["floating", "cantilever"];
/// Lines of Orca's output kept in the log of a slice.
const LOG_LINES: usize = 40;

#[derive(Clone, Debug)]
pub struct OrcaConfig {
    /// The Orca binary or AppImage, as the server config names it. `None` searches the default places.
    pub binary: Option<PathBuf>,
    /// Where slices work: each slice gets a directory of its own under here, removed when done.
    pub work_root: PathBuf,
    /// Per CLI pass. A pass that takes longer is killed.
    pub timeout: Duration,
}

impl Default for OrcaConfig {
    fn default() -> Self {
        Self {
            binary: None,
            work_root: std::env::temp_dir().join("physical-orca"),
            timeout: Duration::from_secs(600),
        }
    }
}

pub struct OrcaSlicer {
    blobs: Arc<dyn BlobStore>,
    config: OrcaConfig,
    seq: AtomicU64,
}

impl OrcaSlicer {
    pub fn new(blobs: Arc<dyn BlobStore>, config: OrcaConfig) -> Self {
        Self {
            blobs,
            config,
            seq: AtomicU64::new(0),
        }
    }

    fn work_dir(&self) -> PathBuf {
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        self.config.work_root.join(format!(
            "slice-{}-{n}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ))
    }
}

/// The Orca binary to run, or `Unavailable` with what to install.
pub fn find_binary(config: &OrcaConfig) -> Result<PathBuf> {
    let unavailable =
        |why: String| WorkerError::Unavailable("orca".into(), format!("{why}; {INSTALL_HINT}"));
    if let Some(p) = &config.binary {
        return if p.is_file() {
            Ok(p.clone())
        } else {
            Err(unavailable(format!(
                "the configured OrcaSlicer {} does not exist",
                p.display()
            )))
        };
    }
    if let Some(home) = std::env::var_os("HOME") {
        let dir = Path::new(&home).join("Applications");
        let mut images: Vec<PathBuf> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("OrcaSlicer") && n.ends_with(".AppImage"))
            })
            .collect();
        images.sort();
        if let Some(img) = images.pop() {
            return Ok(img);
        }
    }
    for name in ["orca-slicer", "orcaslicer", "OrcaSlicer"] {
        if let Some(p) = find_on_path(name) {
            return Ok(p);
        }
    }
    Err(unavailable("no OrcaSlicer was found".into()))
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// The file extension Orca needs to read a model, from its name or its media type.
fn model_extension(model: &physical_types::BlobRef) -> Result<&'static str> {
    let by_name = model
        .name
        .as_deref()
        .and_then(|n| Path::new(n).extension())
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match by_name.as_deref() {
        Some("stl") => return Ok("stl"),
        Some("3mf") => return Ok("3mf"),
        Some("obj") => return Ok("obj"),
        _ => {}
    }
    match model.media_type.as_deref() {
        Some(m) if m.ends_with("stl") => Ok("stl"),
        Some(m) if m.ends_with("3mf") => Ok("3mf"),
        _ => Err(WorkerError::Reported(format!(
            "cannot slice {}: Orca reads STL, 3MF or OBJ",
            model.name.as_deref().unwrap_or(&model.sha256)
        ))),
    }
}

/// The tail of Orca's output, for a log or an error message.
fn tail(text: &str) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(LOG_LINES)..].join("\n")
}

/// Run one Orca pass in `work` (its settings files are relative to it). Killed, group and all, when it outlives
/// `timeout`.
async fn run_pass(
    program: &Path,
    args: &[String],
    work: &Path,
    timeout: Duration,
) -> Result<Output> {
    let name = program.display().to_string();
    let mut cmd = command(&name, args);
    cmd.current_dir(work);
    // AppImages need FUSE to mount themselves; this makes them unpack to a temp dir instead (sandboxes have no FUSE).
    cmd.env("APPIMAGE_EXTRACT_AND_RUN", "1");
    let child = cmd
        .spawn()
        .map_err(|e| WorkerError::Unavailable("orca".into(), spawn_failure(&name, &e)))?;
    let pid = child.id();
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(out)) => Ok(out),
        Ok(Err(e)) => Err(WorkerError::Crashed(format!(
            "OrcaSlicer failed to run: {e}"
        ))),
        Err(_) => {
            tracing::warn!(?pid, ?timeout, "OrcaSlicer pass timed out; killing it");
            kill_group(pid);
            Err(WorkerError::Timeout(timeout))
        }
    }
}

/// Orca's own account of a failed or warned slice (`result.json` in the output directory), when it wrote one.
fn orca_result(work: &Path) -> (Option<String>, Vec<String>) {
    let Ok(text) = std::fs::read_to_string(work.join("result.json")) else {
        return (None, Vec::new());
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return (None, Vec::new());
    };
    let error = v
        .get("error_string")
        .and_then(|e| e.as_str())
        .filter(|e| !e.is_empty())
        .map(str::to_owned);
    let warnings = v
        .get("warnings")
        .and_then(|w| w.as_array())
        .into_iter()
        .flatten()
        .filter_map(|w| w.get("text").and_then(|t| t.as_str()))
        .map(str::to_owned)
        .collect();
    (error, warnings)
}

/// The two CLI passes. Settings and the model are relative to the work directory, where each child runs.
fn pass_args(model_file: &str, work: &Path, extruder_count: usize) -> [Vec<String>; 2] {
    let data = work.join("data").display().to_string();
    let out = work.display().to_string();
    let (machine, process) = ("machine.json", "process.json");
    let filaments = vec!["filament.json"; extruder_count.max(1)].join(";");
    [
        vec![
            "--datadir".into(),
            data.clone(),
            "--assemble".into(),
            // Let Orca place the part on the plate: a model built at the origin would otherwise hang off the
            // bed's corner. Orientation stays as designed (`--orient 0`).
            "--arrange".into(),
            "1".into(),
            "--orient".into(),
            "0".into(),
            "--load-settings".into(),
            format!("{machine};{process}"),
            "--load-filaments".into(),
            filaments,
            "--outputdir".into(),
            out.clone(),
            "--export-3mf".into(),
            "project.3mf".into(),
            model_file.into(),
        ],
        vec![
            "--datadir".into(),
            data,
            "--slice".into(),
            "0".into(),
            "--outputdir".into(),
            out,
            "--export-statistics".into(),
            "project.3mf".into(),
        ],
    ]
}

fn write_settings(work: &Path, plan: &SlicePlan) -> std::io::Result<()> {
    std::fs::write(work.join("machine.json"), &plan.machine)?;
    let pretty = |v: &serde_json::Value| serde_json::to_string_pretty(v).unwrap_or_default();
    std::fs::write(work.join("process.json"), pretty(&plan.process))?;
    std::fs::write(work.join("filament.json"), pretty(&plan.filament))?;
    Ok(())
}

impl OrcaSlicer {
    async fn slice_in(&self, work: &Path, req: &SliceRequest, log: &mut String) -> Result<Vec<u8>> {
        let program = find_binary(&self.config)?;
        let plan = presets::plan(req)?;
        let ext = model_extension(&req.model)?;
        let local = self
            .blobs
            .local_path(&req.model.sha256)
            .await
            .map_err(|e| WorkerError::Reported(format!("could not read the model: {e}")))?;
        let model_file = format!("model.{ext}");
        tokio::fs::copy(&local, work.join(&model_file))
            .await
            .map_err(|e| {
                WorkerError::Reported(format!("could not copy the model for Orca: {e}"))
            })?;
        tokio::fs::create_dir_all(work.join("data"))
            .await
            .map_err(|e| WorkerError::Reported(format!("could not prepare the slice: {e}")))?;
        write_settings(work, &plan)
            .map_err(|e| WorkerError::Reported(format!("could not write the settings: {e}")))?;

        let [assemble, slice] = pass_args(&model_file, work, plan.extruder_count);
        for (n, args) in [assemble, slice].into_iter().enumerate() {
            let out = run_pass(&program, &args, work, self.config.timeout).await?;
            log.push_str(&format!("$ orca pass {}\n", n + 1));
            log.push_str(&tail(&format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )));
            log.push('\n');
            let (error, warnings) = orca_result(work);
            if !out.status.success() {
                let why = error.unwrap_or_else(|| tail(&String::from_utf8_lossy(&out.stderr)));
                return Err(WorkerError::Reported(format!(
                    "OrcaSlicer failed (exit {}): {why}",
                    out.status.code().map_or("signal".into(), |c| c.to_string())
                )));
            }
            if n == 1 {
                let alerts: Vec<&String> = warnings
                    .iter()
                    .filter(|w| {
                        let l = w.to_lowercase();
                        STABILITY_ALERTS.iter().any(|a| l.contains(a))
                    })
                    .collect();
                if !req.supports && !alerts.is_empty() {
                    return Err(WorkerError::Reported(format!(
                        "OrcaSlicer stability alert with supports off: {} (fix the geometry, orient it \
                         differently, or slice with supports)",
                        alerts
                            .iter()
                            .map(|s| s.as_str())
                            .collect::<Vec<_>>()
                            .join(" | ")
                    )));
                }
                for w in warnings {
                    log.push_str(&format!("warning: {w}\n"));
                }
            }
        }
        let mut gcode = tokio::fs::read(work.join("plate_1.gcode"))
            .await
            .map_err(|_| {
                WorkerError::Reported("OrcaSlicer wrote no G-code for the model".into())
            })?;
        // A missing picture does not make the print wrong, so it is a warning and not a failed slice.
        let project = work.join("project.3mf");
        let (gcode, drawn) = tokio::task::spawn_blocking(move || {
            let drawn = thumbnail::embed(&mut gcode, &project, &plan.machine);
            (gcode, drawn)
        })
        .await
        .map_err(|e| WorkerError::Crashed(format!("drawing the preview picture failed: {e}")))?;
        if let Err(why) = drawn {
            tracing::warn!(%why, "the G-code has no preview picture");
            log.push_str(&format!(
                "warning: the G-code has no preview picture: {why}\n"
            ));
        }
        Ok(gcode)
    }
}

#[async_trait]
impl Slicer for OrcaSlicer {
    async fn slice(&self, req: SliceRequest) -> Result<SliceResult> {
        let work = self.work_dir();
        tokio::fs::create_dir_all(&work).await.map_err(|e| {
            WorkerError::Reported(format!("could not create a work directory: {e}"))
        })?;
        let mut log = String::new();
        let result = self.slice_in(&work, &req, &mut log).await;
        let _ = tokio::fs::remove_dir_all(&work).await;
        let gcode = result?;
        let name = req
            .model
            .name
            .as_deref()
            .and_then(|n| Path::new(n).file_stem())
            .and_then(|s| s.to_str())
            .map_or_else(|| "part".to_owned(), str::to_owned);
        let blob = self
            .blobs
            .put(
                Bytes::from(gcode),
                Some(format!("{name}.gcode")),
                Some("text/x.gcode".into()),
            )
            .await
            .map_err(|e| WorkerError::Reported(format!("could not store the G-code: {e}")))?;
        Ok(SliceResult { gcode: blob, log })
    }

    fn presets(&self) -> Vec<PresetFamily> {
        presets::families()
    }
}
