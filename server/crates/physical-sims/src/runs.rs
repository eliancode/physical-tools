//! Runs: starting a program from a simulator's environment, watching it, and keeping its record. Each run is a folder
//! under the store's `runs/`: `run.json` holds the record (rewritten atomically as the run changes state) and
//! `stdout.log` and `stderr.log` hold the output. A supervisor task watches each run this process started. A run whose
//! process is gone (for example after a server restart) is marked `lost` when it is next read. A process is identified
//! by its pid and its start time from `/proc`, so a reused pid is never mistaken for a run.

use crate::catalog::{Catalog, Simulator};
use crate::error::SimError;
use crate::install::{self, activated_env};
use crate::status::Status;
use crate::store::{LockError, Receipt, RunsGate, SimLock, Store, write_atomic};
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex as AsyncMutex, watch};

/// The time limit of a run when the request does not give one.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);

/// The longest time limit a run may ask for.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a stopped run may take to exit after SIGTERM before its group gets SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(10);

/// How long `cancel` waits for an in-process run to report that it has ended.
const CANCEL_WAIT: Duration = Duration::from_secs(15);

/// Lines of each log returned in a [`RunView`], and the longest kept per line.
const TAIL_LINES: usize = 40;
const TAIL_LINE_CHARS: usize = 400;

/// Bytes read from the end of a log to find its last lines. Long enough for [`TAIL_LINES`] normal lines.
const TAIL_BYTES: u64 = 256 * 1024;

/// Most changed files listed in a record. The rest are counted by `files_changed_truncated`.
pub const MAX_FILES_CHANGED: usize = 200;

/// How deep and how many entries the folder scan looks at, before and after a run.
const SCAN_MAX_DEPTH: usize = 6;
const SCAN_MAX_ENTRIES: usize = 20_000;

/// How often `wait` re-reads a run that another process owns.
const POLL: Duration = Duration::from_millis(500);

/// Executables listed in an error message, at most.
const PROGRAMS_LISTED: usize = 30;

/// Longest `question` and `decision` of a run, in characters.
pub const MAX_PURPOSE_CHARS: usize = 200;

/// Longest `assumptions` of a run, in characters.
pub const MAX_ASSUMPTIONS_CHARS: usize = 400;

/// Why a run exists. Every run states it, so the person can see on the card why the agent spent the time, and the
/// result is read against the right question.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Purpose {
    /// What the run should find out, such as "Does the clip hold 20 N without yielding?".
    pub question: String,
    /// What changes depending on the answer, such as "If not, add a rib and go to 4 walls.".
    pub decision: String,
    /// Load, fixation and material values the model uses, such as "20 N on the tip, base fixed, PETG E=2.1 GPa
    /// across layers, safety factor 2".
    pub assumptions: String,
}

impl Purpose {
    /// Checks that each part is there and short. The limits keep the card readable.
    pub fn check(&self) -> Result<(), SimError> {
        let mut problems = Vec::new();
        for (name, text, max) in [
            ("question", &self.question, MAX_PURPOSE_CHARS),
            ("decision", &self.decision, MAX_PURPOSE_CHARS),
            ("assumptions", &self.assumptions, MAX_ASSUMPTIONS_CHARS),
        ] {
            let n = text.trim().chars().count();
            if n == 0 {
                problems.push(format!("`{name}` is empty"));
            } else if n > max {
                problems.push(format!(
                    "`{name}` has {n} characters, at most {max} are allowed"
                ));
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(SimError::InvalidRequest(format!(
                "every run says why it exists: {}. Give the `question` the run answers, the `decision` that \
                 depends on the answer, and the `assumptions` (load, fixation, material values, safety factor), \
                 each short. If no answer would change the design, the material or the print orientation, do not \
                 run it.",
                problems.join("; ")
            )))
        }
    }

    fn trimmed(&self) -> Purpose {
        Purpose {
            question: self.question.trim().to_string(),
            decision: self.decision.trim().to_string(),
            assumptions: self.assumptions.trim().to_string(),
        }
    }
}

/// A request to run one program of a simulator's environment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRequest {
    pub simulator: String,
    /// A bare name (no `/`): an executable in the environment's `bin/`, and allowed by the catalog entry.
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// The working folder. Must be absolute and exist. The roots fence is applied by the MCP layer, not here.
    pub cwd: PathBuf,
    /// Serialized as seconds. Must be more than zero and at most [`MAX_TIMEOUT`].
    #[serde(default = "default_timeout", with = "seconds")]
    pub timeout: Duration,
    /// Why the run exists. Required: a run without it is refused.
    pub purpose: Purpose,
}

fn default_timeout() -> Duration {
    DEFAULT_TIMEOUT
}

/// Durations as a number of seconds in JSON.
mod seconds {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::time::Duration;

    pub fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_f64(d.as_secs_f64())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        let secs = f64::deserialize(d)?;
        Duration::try_from_secs_f64(secs).map_err(serde::de::Error::custom)
    }
}

/// Where a run stands. `Running` is the only state with a live process; the others are final.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    /// Exit code 0.
    Succeeded,
    /// Any other exit, including death by a signal nobody asked for.
    Failed,
    TimedOut,
    Cancelled,
    /// The process was gone when the record was next read, without a recorded result.
    Lost,
}

impl RunState {
    pub fn as_str(self) -> &'static str {
        match self {
            RunState::Running => "running",
            RunState::Succeeded => "succeeded",
            RunState::Failed => "failed",
            RunState::TimedOut => "timed_out",
            RunState::Cancelled => "cancelled",
            RunState::Lost => "lost",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Created,
    Modified,
}

/// One file under the working folder that a run created or changed. `path` is relative to the working folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: PathBuf,
    pub kind: FileKind,
    pub size_bytes: u64,
}

/// The record of one run, as stored in `runs/<id>/run.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub id: String,
    pub simulator: String,
    /// The catalog version the environment was installed from.
    pub simulator_version: String,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub state: RunState,
    pub pid: Option<u32>,
    /// Field 22 of `/proc/<pid>/stat`. Together with the pid it identifies the process.
    pub pid_start_time: Option<u64>,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub duration_s: Option<f64>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub timeout_s: f64,
    /// Something the agent should know about the run, such as an outdated install.
    pub warning: Option<String>,
    /// Why the run exists. `None` only in records written before runs had to say why.
    #[serde(default)]
    pub purpose: Option<Purpose>,
    pub files_changed: Vec<FileChange>,
    pub files_changed_truncated: bool,
}

/// Where the two logs of a run are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogPaths {
    pub stdout: PathBuf,
    pub stderr: PathBuf,
}

/// A run as callers show it: the record, the last lines of each log and the log paths.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunView {
    #[serde(flatten)]
    pub record: RunRecord,
    pub stdout_tail: Vec<String>,
    pub stderr_tail: Vec<String>,
    pub log_paths: LogPaths,
}

/// The state of an in-process run as its supervisor and `cancel`/`wait` see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LivePhase {
    Running,
    CancelRequested,
    /// The record is final and the lock is released.
    Finished,
}

/// An activated environment: every variable the environment's activation leaves behind.
type Env = Arc<HashMap<String, String>>;

struct Inner {
    store: Store,
    catalog: Catalog,
    max_parallel: usize,
    /// Serializes starts in this process, so two starts cannot both pass the parallel-runs check.
    start_gate: AsyncMutex<()>,
    /// Activated environments by (simulator id, installed_at), so each install is activated once.
    envs: Mutex<HashMap<(String, String), Env>>,
    /// Runs this process is supervising, by id.
    live: Mutex<HashMap<String, Arc<watch::Sender<LivePhase>>>>,
}

/// Starts, watches, cancels and lists runs. Cheap to clone: clones share the same store, catalog and live runs.
#[derive(Clone)]
pub struct RunManager {
    inner: Arc<Inner>,
}

impl RunManager {
    /// A manager over `store`, with `catalog` deciding what may run. At most `max_parallel` runs go at once.
    pub fn new(store: Store, catalog: Catalog, max_parallel: usize) -> Self {
        RunManager {
            inner: Arc::new(Inner {
                store,
                catalog,
                max_parallel,
                start_gate: AsyncMutex::new(()),
                envs: Mutex::new(HashMap::new()),
                live: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Starts a run and returns its record once the process is running. Every refusal is checked before anything is
    /// spawned, in this order: the simulator is known, installed and not broken, the program is allowed and present,
    /// the folder exists, the time limit is in range, and the parallel limit has room. Nothing is installed here.
    pub async fn start(&self, req: RunRequest) -> Result<RunRecord, SimError> {
        let inner = &self.inner;
        let store = &inner.store;
        let entry = inner.catalog.require(&req.simulator)?.clone();
        req.purpose.check()?;
        let _gate = inner.start_gate.lock().await;

        let warning = match install::status(store, &entry).status {
            Status::NotInstalled => {
                return Err(SimError::not_installed(&entry.id, entry.approx_size_mb));
            }
            Status::Installing { .. } => {
                return Err(SimError::Busy {
                    id: entry.id.clone(),
                    what: "being installed, so a run cannot start yet; wait for the install to finish (the \
                           install reports its progress)"
                        .into(),
                });
            }
            Status::Broken { reason } => {
                return Err(SimError::Broken {
                    id: entry.id.clone(),
                    reason,
                });
            }
            Status::Installed { .. } => None,
            Status::Outdated {
                installed_version,
                catalog_version,
            } => Some(format!(
                "installed {installed_version}, catalog pins {catalog_version}; reinstall with \
                 `install_simulator` and force=true to use the pinned version"
            )),
        };

        let bin = store.env_dir(&entry.id).join("bin");
        check_program(&entry, &bin, &req.program)?;
        check_cwd(&req.cwd)?;
        check_timeout(req.timeout)?;

        let lock = SimLock::shared_nonblocking(store, &entry.id).map_err(|e| match e {
            LockError::Busy { id } => SimError::Busy {
                id,
                what: "being installed or uninstalled, so a run cannot start now; wait for that to finish".into(),
            },
            LockError::Io(e) => e,
        })?;
        let receipt = Receipt::read(&store.receipt_path(&entry.id))?
            .ok_or_else(|| SimError::not_installed(&entry.id, entry.approx_size_mb))?;
        let env = self
            .environment(&entry.id, &receipt.installed_at, store.env_dir(&entry.id))
            .await?;

        store.ensure_dirs()?;
        let before = scan_async(req.cwd.clone()).await;

        // The parallel limit is counted across processes: the count, the record write and the spawn happen under one
        // blocking lock, so two processes cannot both take the last slot. Nothing in this block awaits.
        let gate = RunsGate::take(store)?;
        let running = running_runs(store)?;
        if running.len() >= inner.max_parallel {
            return Err(SimError::TooManyRuns {
                max: inner.max_parallel,
                running: running.iter().map(|r| r.id.clone()).collect(),
            });
        }
        let (id, dir) = create_run_dir(store)?;
        let stdout = File::create(dir.join("stdout.log")).map_err(|e| SimError::io_at(&dir, e));
        let stderr = File::create(dir.join("stderr.log")).map_err(|e| SimError::io_at(&dir, e));
        let (stdout, stderr) = match (stdout, stderr) {
            (Ok(out), Ok(err)) => (out, err),
            (Err(e), _) | (_, Err(e)) => {
                let _ = fs::remove_dir_all(&dir);
                return Err(e);
            }
        };

        let program_path = bin.join(&req.program);
        let spawned = Command::new(&program_path)
            .args(&req.args)
            .current_dir(&req.cwd)
            // The activated environment is the whole environment: nothing from the host is inherited.
            .env_clear()
            .envs(env.iter())
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .process_group(0)
            .kill_on_drop(false)
            .spawn();
        let child = match spawned {
            Ok(child) => child,
            Err(e) => {
                let _ = fs::remove_dir_all(&dir);
                return Err(SimError::io(
                    format!("Cannot start `{}`", program_path.display()),
                    e,
                ));
            }
        };

        let pid = child.id();
        let record = RunRecord {
            id: id.clone(),
            simulator: entry.id.clone(),
            simulator_version: receipt.catalog_version.clone(),
            program: req.program.clone(),
            args: req.args.clone(),
            cwd: req.cwd.clone(),
            state: RunState::Running,
            pid,
            pid_start_time: pid.and_then(proc_start_time),
            started_at: now_stamp(),
            ended_at: None,
            duration_s: None,
            exit_code: None,
            signal: None,
            timeout_s: req.timeout.as_secs_f64(),
            warning,
            purpose: Some(req.purpose.trimmed()),
            files_changed: Vec::new(),
            files_changed_truncated: false,
        };
        if let Err(e) = write_record(store, &record) {
            // Without a record the run cannot be found again, so it must not keep running.
            signal_group(pid.and_then(pgid_of), libc::SIGKILL);
            return Err(e);
        }
        drop(gate);

        let (phase_tx, phase_rx) = watch::channel(LivePhase::Running);
        let phase = Arc::new(phase_tx);
        locked(&inner.live).insert(id, phase.clone());
        tokio::spawn(supervise(Supervisor {
            inner: self.inner.clone(),
            child,
            record: record.clone(),
            lock,
            phase,
            rx: phase_rx,
            before,
            started: Instant::now(),
            timeout: req.timeout,
            pgid: pid.and_then(pgid_of),
        }));
        Ok(record)
    }

    /// Waits until the run is no longer running or `max_wait` has passed, then returns it. The run keeps going if
    /// the wait ends first; check the state in the returned view.
    pub async fn wait(&self, id: &str, max_wait: Duration) -> Result<RunView, SimError> {
        check_run_id(id)?;
        if let Some(phase) = self.live_phase(id) {
            let mut rx = phase.subscribe();
            let _ =
                tokio::time::timeout(max_wait, rx.wait_for(|p| *p == LivePhase::Finished)).await;
            return self.get(id);
        }
        let deadline = Instant::now() + max_wait;
        loop {
            let view = self.get(id)?;
            let now = Instant::now();
            if view.record.state != RunState::Running || now >= deadline {
                return Ok(view);
            }
            tokio::time::sleep(POLL.min(deadline - now)).await;
        }
    }

    /// The run with this id and the last lines of its logs. A run whose process is gone is marked `lost` here.
    pub fn get(&self, id: &str) -> Result<RunView, SimError> {
        check_run_id(id)?;
        let store = &self.inner.store;
        let record = self.settled(read_record(store, id)?)?;
        Ok(view(store, record))
    }

    /// The most recent runs, newest first by start time.
    pub fn list(&self, limit: usize) -> Result<Vec<RunRecord>, SimError> {
        let mut runs = read_all(&self.inner.store, |id| self.is_live(id))?;
        runs.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        runs.truncate(limit);
        Ok(runs)
    }

    /// Stops a running run. An in-process run gets SIGTERM, then SIGKILL after 10 s, and this waits up to 15 s for it
    /// to report its end. A run of another process that is still alive gets the same signals, and is marked
    /// `cancelled` here.
    pub async fn cancel(&self, id: &str) -> Result<RunView, SimError> {
        check_run_id(id)?;
        if let Some(phase) = self.live_phase(id) {
            phase.send_if_modified(|p| {
                let changed = *p == LivePhase::Running;
                if changed {
                    *p = LivePhase::CancelRequested;
                }
                changed
            });
            let mut rx = phase.subscribe();
            let _ =
                tokio::time::timeout(CANCEL_WAIT, rx.wait_for(|p| *p == LivePhase::Finished)).await;
            return self.get(id);
        }
        let store = &self.inner.store;
        let record = self.settled(read_record(store, id)?)?;
        if record.state != RunState::Running {
            return Err(SimError::RunNotRunning {
                id: id.to_string(),
                state: record.state.as_str().to_string(),
            });
        }
        let pgid = record.pid.and_then(pgid_of);
        signal_group(pgid, libc::SIGTERM);
        if !wait_until(KILL_GRACE, || !owner_alive(&record)).await {
            signal_group(pgid, libc::SIGKILL);
            wait_until(Duration::from_secs(2), || !owner_alive(&record)).await;
        }
        let mut cancelled = record;
        cancelled.state = RunState::Cancelled;
        cancelled.ended_at = Some(now_stamp());
        write_record(store, &cancelled)?;
        self.get(id)
    }

    /// The environment of a simulator, activated once per install. Activation can run the environment's own scripts,
    /// so it happens on a blocking thread.
    async fn environment(
        &self,
        id: &str,
        installed_at: &str,
        prefix: PathBuf,
    ) -> Result<Env, SimError> {
        let key = (id.to_string(), installed_at.to_string());
        if let Some(env) = locked(&self.inner.envs).get(&key) {
            return Ok(env.clone());
        }
        let env = tokio::task::spawn_blocking(move || activated_env(&prefix))
            .await
            .map_err(background)??;
        let env = Arc::new(env);
        let mut cache = locked(&self.inner.envs);
        cache.retain(|cached, _| cached.0 != id);
        cache.insert(key, env.clone());
        Ok(env)
    }

    fn live_phase(&self, id: &str) -> Option<Arc<watch::Sender<LivePhase>>> {
        locked(&self.inner.live).get(id).cloned()
    }

    fn is_live(&self, id: &str) -> bool {
        locked(&self.inner.live).contains_key(id)
    }

    /// Marks a run `lost` if its process is gone. A run this process supervises is never marked, because its
    /// supervisor writes the final record.
    fn settled(&self, record: RunRecord) -> Result<RunRecord, SimError> {
        if self.is_live(&record.id) {
            return Ok(record);
        }
        settle(&self.inner.store, record)
    }
}

/// Every run still going, store-wide, after marking the ones whose process is gone as `lost`. Used by the parallel
/// limit, by uninstall and by the doctor.
pub fn running_runs(store: &Store) -> Result<Vec<RunRecord>, SimError> {
    Ok(read_all(store, |_| false)?
        .into_iter()
        .filter(|r| r.state == RunState::Running)
        .collect())
}

/// Reads every run record, in no particular order. `is_live` says which runs this process supervises.
fn read_all(store: &Store, is_live: impl Fn(&str) -> bool) -> Result<Vec<RunRecord>, SimError> {
    let dir = store.runs_dir();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(SimError::io_at(&dir, e)),
    };
    let mut runs = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if check_run_id(&name).is_err() {
            continue;
        }
        match read_record(store, &name) {
            Ok(record) if is_live(&name) => runs.push(record),
            Ok(record) => match settle(store, record) {
                Ok(record) => runs.push(record),
                Err(e) => tracing::warn!("cannot settle run {name}: {e}"),
            },
            Err(e) => tracing::warn!("cannot read run {name}: {e}"),
        }
    }
    Ok(runs)
}

/// Marks a `running` record `lost` when its process is gone. Re-reads first, so a run that has just written its final
/// record is not overwritten.
fn settle(store: &Store, record: RunRecord) -> Result<RunRecord, SimError> {
    if record.state != RunState::Running || owner_alive(&record) {
        return Ok(record);
    }
    let mut current = read_record(store, &record.id)?;
    if current.state != RunState::Running || owner_alive(&current) {
        return Ok(current);
    }
    current.state = RunState::Lost;
    current.ended_at = Some(now_stamp());
    if let Err(e) = write_record(store, &current) {
        tracing::warn!("cannot mark run {} lost: {e}", current.id);
    }
    Ok(current)
}

/// What the supervisor needs to watch one run to its end.
struct Supervisor {
    inner: Arc<Inner>,
    child: Child,
    record: RunRecord,
    lock: SimLock,
    phase: Arc<watch::Sender<LivePhase>>,
    rx: watch::Receiver<LivePhase>,
    before: Snapshot,
    started: Instant,
    timeout: Duration,
    pgid: Option<i32>,
}

enum Outcome {
    Exited(Option<ExitStatus>),
    Stopped(RunState),
}

/// Waits for the run to end, by its own exit, its time limit or a cancel request, then writes the final record. The
/// shared lock is released before the run is reported as finished, so an uninstall that follows `wait` succeeds.
async fn supervise(s: Supervisor) {
    let Supervisor {
        inner,
        mut child,
        mut record,
        lock,
        phase,
        mut rx,
        before,
        started,
        timeout,
        pgid,
    } = s;

    let outcome = tokio::select! {
        status = child.wait() => Outcome::Exited(status.ok()),
        _ = tokio::time::sleep(timeout) => Outcome::Stopped(RunState::TimedOut),
        _ = cancel_requested(&mut rx) => Outcome::Stopped(RunState::Cancelled),
    };
    let (status, state) = match outcome {
        Outcome::Exited(status) => {
            let state = if status.and_then(|s| s.code()) == Some(0) {
                RunState::Succeeded
            } else {
                RunState::Failed
            };
            (status, state)
        }
        Outcome::Stopped(state) => (stop_group(&mut child, pgid).await, state),
    };

    let store = &inner.store;
    // A cancel from another process writes `cancelled` itself; that result stands.
    let on_disk = read_record(store, &record.id).ok();
    record.state = if on_disk.map(|r| r.state) == Some(RunState::Cancelled) {
        RunState::Cancelled
    } else {
        state
    };
    record.exit_code = status.and_then(|s| s.code());
    record.signal = status.and_then(|s| s.signal());
    record.ended_at = Some(now_stamp());
    record.duration_s = Some(started.elapsed().as_secs_f64());
    let after = scan_async(record.cwd.clone()).await;
    let (files, truncated) = diff(&before, &after);
    record.files_changed = files;
    record.files_changed_truncated = truncated;
    if let Err(e) = write_record(store, &record) {
        tracing::error!("cannot write the final record of run {}: {e}", record.id);
    }
    drop(lock);
    phase.send_replace(LivePhase::Finished);
    locked(&inner.live).remove(&record.id);
}

/// Resolves when a cancel is requested. Never resolves if the phase channel is gone, which cannot happen while the
/// supervisor holds its sender.
async fn cancel_requested(rx: &mut watch::Receiver<LivePhase>) {
    if rx
        .wait_for(|p| *p == LivePhase::CancelRequested)
        .await
        .is_err()
    {
        std::future::pending::<()>().await;
    }
}

/// SIGTERM to the process group, then SIGKILL after [`KILL_GRACE`] while the leader or anything else in the group is
/// still alive. Returns the leader's exit status when it is known.
async fn stop_group(child: &mut Child, pgid: Option<i32>) -> Option<ExitStatus> {
    signal_group(pgid, libc::SIGTERM);
    let deadline = Instant::now() + KILL_GRACE;
    let mut status = None;
    loop {
        if status.is_none() {
            status = child.try_wait().ok().flatten();
        }
        if status.is_some() && !group_alive(pgid) {
            return status;
        }
        if Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    signal_group(pgid, libc::SIGKILL);
    if status.is_none() {
        status = child.wait().await.ok();
    }
    status
}

/// Sends `sig` to the process group `pgid`. Does nothing without a group, so it can never signal our own group.
fn signal_group(pgid: Option<i32>, sig: libc::c_int) {
    let Some(pgid) = pgid.filter(|p| *p > 1) else {
        return;
    };
    // SAFETY: kill(2) with a negative pid signals a process group; it touches no memory of ours.
    unsafe {
        libc::kill(-pgid, sig);
    }
}

/// Whether anything is left in the process group `pgid`.
fn group_alive(pgid: Option<i32>) -> bool {
    let Some(pgid) = pgid.filter(|p| *p > 1) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the group exists; it touches no memory of ours.
    unsafe { libc::kill(-pgid, 0) == 0 }
}

/// Polls `done` every 100 ms until it holds or `limit` passes. Returns whether it held.
async fn wait_until(limit: Duration, done: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The process group of a run. Runs are their own group leaders, so the group id is the pid.
fn pgid_of(pid: u32) -> Option<i32> {
    i32::try_from(pid).ok().filter(|p| *p > 1)
}

/// The start time of a process (field 22 of `/proc/<pid>/stat`), or `None` if it is gone.
fn proc_start_time(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name sits in parentheses and may contain spaces. The fields after it start with the state (field 3).
    let after = stat.get(stat.rfind(')')? + 1..)?;
    after.split_whitespace().nth(19)?.parse().ok()
}

/// Whether the process that a record names is still the same process.
fn owner_alive(record: &RunRecord) -> bool {
    match (record.pid, record.pid_start_time) {
        (Some(pid), Some(start)) => proc_start_time(pid) == Some(start),
        _ => false,
    }
}

/// Files under a working folder: relative path to (modification time, size). Only regular files are kept.
type Snapshot = HashMap<PathBuf, (SystemTime, u64)>;

/// Walks `root` (at most [`SCAN_MAX_DEPTH`] levels, [`SCAN_MAX_ENTRIES`] entries, `.git` skipped) and records each file.
fn scan(root: &Path) -> Snapshot {
    let mut out = Snapshot::new();
    let mut visited = 0usize;
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > SCAN_MAX_ENTRIES {
                return out;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                if entry.file_name() != ".git" && depth < SCAN_MAX_DEPTH {
                    stack.push((path, depth + 1));
                }
            } else if kind.is_file()
                && let Ok(meta) = entry.metadata()
                && let (Ok(modified), Ok(rel)) = (meta.modified(), path.strip_prefix(root))
            {
                out.insert(rel.to_path_buf(), (modified, meta.len()));
            }
        }
    }
    out
}

async fn scan_async(root: PathBuf) -> Snapshot {
    tokio::task::spawn_blocking(move || scan(&root))
        .await
        .unwrap_or_default()
}

/// The files created or changed between two scans, sorted by path, and whether the list was cut.
fn diff(before: &Snapshot, after: &Snapshot) -> (Vec<FileChange>, bool) {
    let mut changes: Vec<FileChange> = after
        .iter()
        .filter_map(|(path, &(modified, size))| {
            let kind = match before.get(path) {
                None => FileKind::Created,
                Some(&old) if old != (modified, size) => FileKind::Modified,
                Some(_) => return None,
            };
            Some(FileChange {
                path: path.clone(),
                kind,
                size_bytes: size,
            })
        })
        .collect();
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    let truncated = changes.len() > MAX_FILES_CHANGED;
    changes.truncate(MAX_FILES_CHANGED);
    (changes, truncated)
}

fn check_program(entry: &Simulator, bin: &Path, program: &str) -> Result<(), SimError> {
    let bare = !program.is_empty()
        && program != "."
        && program != ".."
        && !program.contains('/')
        && !program.contains('\0');
    if !bare {
        let example = entry.programs.first().map(String::as_str).unwrap_or("ccx");
        return Err(SimError::InvalidRequest(format!(
            "`program` must be the bare name of a program, such as `{example}`, not a path. Call \
             `simulator_info` to see the programs of `{}`.",
            entry.id
        )));
    }
    if !entry.allows_program(program) {
        return Err(SimError::ProgramNotAllowed {
            id: entry.id.clone(),
            program: program.to_string(),
            allowed: entry.programs.clone(),
        });
    }
    if !is_executable(&bin.join(program)) {
        return Err(SimError::ProgramNotFound {
            id: entry.id.clone(),
            program: program.to_string(),
            in_bin: list_programs(bin),
        });
    }
    Ok(())
}

/// The executables in `bin`, by name, at most [`PROGRAMS_LISTED`].
fn list_programs(bin: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(bin) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| is_executable(&e.path()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names.truncate(PROGRAMS_LISTED);
    names
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn check_cwd(cwd: &Path) -> Result<(), SimError> {
    if !cwd.is_absolute() {
        return Err(SimError::InvalidRequest(format!(
            "`cwd` must be an absolute path, got `{}`.",
            cwd.display()
        )));
    }
    if !cwd.is_dir() {
        return Err(SimError::InvalidRequest(format!(
            "`cwd` `{}` is not an existing folder. Create it first, or pass a folder that exists.",
            cwd.display()
        )));
    }
    Ok(())
}

fn check_timeout(timeout: Duration) -> Result<(), SimError> {
    if timeout.is_zero() || timeout > MAX_TIMEOUT {
        return Err(SimError::InvalidRequest(format!(
            "`timeout` must be more than 0 s and at most {} s (24 h), got {} s.",
            MAX_TIMEOUT.as_secs(),
            timeout.as_secs_f64()
        )));
    }
    Ok(())
}

/// Run ids are `run_` and lowercase letters or digits. Checked on every input, so an id cannot escape the runs folder.
fn check_run_id(id: &str) -> Result<(), SimError> {
    let valid = id.strip_prefix("run_").is_some_and(|rest| {
        !rest.is_empty()
            && rest.len() <= 64
            && rest
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    });
    if valid {
        Ok(())
    } else {
        Err(SimError::InvalidRequest(format!(
            "`{id}` is not a run id. Run ids look like `run_3k9x2b7qz1ac`; list them with `simulation_status`."
        )))
    }
}

/// A new run id, with its folder created so two runs can never share one. The random tail of a v7 uuid is used, since
/// its head is only the time.
fn create_run_dir(store: &Store) -> Result<(String, PathBuf), SimError> {
    for _ in 0..8 {
        let simple = uuid::Uuid::now_v7().simple().to_string();
        let id = format!("run_{}", &simple[simple.len() - 12..]);
        let dir = store.runs_dir().join(&id);
        match fs::create_dir(&dir) {
            Ok(()) => return Ok((id, dir)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(SimError::io_at(&dir, e)),
        }
    }
    Err(SimError::io(
        "Cannot create a folder for a new run",
        std::io::Error::other("no free run id after 8 tries"),
    ))
}

fn write_record(store: &Store, record: &RunRecord) -> Result<(), SimError> {
    let json = serde_json::to_vec_pretty(record).map_err(|e| SimError::Data {
        what: "the run record".into(),
        detail: e.to_string(),
    })?;
    write_atomic(&store.runs_dir().join(&record.id).join("run.json"), &json)
}

fn read_record(store: &Store, id: &str) -> Result<RunRecord, SimError> {
    let path = store.runs_dir().join(id).join("run.json");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(SimError::RunNotFound { id: id.to_string() });
        }
        Err(e) => return Err(SimError::io_at(&path, e)),
    };
    serde_json::from_str(&text).map_err(|e| SimError::Data {
        what: format!("the run record `{}`", path.display()),
        detail: e.to_string(),
    })
}

/// The last lines of a log, at most [`TAIL_LINES`] of them, each cut to [`TAIL_LINE_CHARS`] characters. Reads only the
/// end of the file, so a large log costs little.
fn tail(path: &Path) -> Vec<String> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = text.lines().collect();
    if start > 0 && !lines.is_empty() {
        // The first line may begin before the bytes read.
        lines.remove(0);
    }
    let from = lines.len().saturating_sub(TAIL_LINES);
    lines[from..]
        .iter()
        .map(|line| line.chars().take(TAIL_LINE_CHARS).collect())
        .collect()
}

fn view(store: &Store, record: RunRecord) -> RunView {
    let dir = store.runs_dir().join(&record.id);
    let log_paths = LogPaths {
        stdout: dir.join("stdout.log"),
        stderr: dir.join("stderr.log"),
    };
    RunView {
        stdout_tail: tail(&log_paths.stdout),
        stderr_tail: tail(&log_paths.stderr),
        log_paths,
        record,
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn background(e: tokio::task::JoinError) -> SimError {
    SimError::io("A background task failed", std::io::Error::other(e))
}

fn now_stamp() -> String {
    // Fixed width, so the strings sort in time order.
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn the_runs_gate_is_exclusive_across_handles() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sims"));
        store.ensure_dirs().unwrap();
        let held = RunsGate::take(&store).unwrap();
        let (tx, rx) = mpsc::channel();
        let other = store.clone();
        std::thread::spawn(move || {
            let gate = RunsGate::take(&other).unwrap();
            tx.send(()).unwrap();
            drop(gate);
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "the second taker must wait while the first holds the gate"
        );
        drop(held);
        rx.recv_timeout(Duration::from_secs(10))
            .expect("the second taker gets the gate once the first lets go");
    }
}
