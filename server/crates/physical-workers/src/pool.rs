//! The worker pool: one long-lived child per `WorkerSpec`, started on first use, many calls in flight at once.
//!
//! - Requests carry ids; a reader task matches each reply line to its caller, so calls are multiplexed.
//! - A call that outlives its timeout kills the worker's whole process group (a hung worker cannot be trusted with
//!   the next request); the other calls in flight on it fail as crashed, and the next call starts a fresh one.
//! - A worker that exits by itself is restarted on the next call, after a backoff that doubles with every crash in a
//!   row (`PoolConfig`) and resets on the first good reply.
//! - stderr goes to `tracing` line by line; its last lines are put into the crash message.
//! - Dropping the pool kills every worker's process group.

use crate::process::{command, kill_group, spawn_failure};
use crate::{Result, WorkerCaller, WorkerError, WorkerSpec};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::oneshot;

/// Lines of stderr kept for the crash message.
const STDERR_TAIL: usize = 20;

#[derive(Clone, Debug)]
pub struct PoolConfig {
    /// Wait before the first restart after a crash; doubles per crash in a row.
    pub backoff_base: Duration,
    pub backoff_max: Duration,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            backoff_base: Duration::from_millis(250),
            backoff_max: Duration::from_secs(30),
        }
    }
}

type Reply = Result<Value>;
enum PendingState {
    Open(HashMap<u64, oneshot::Sender<Reply>>),
    Closed(String),
}
type Pending = Mutex<PendingState>;

/// One running child.
struct Proc {
    pid: Option<u32>,
    stdin: tokio::sync::Mutex<ChildStdin>,
    pending: Arc<Pending>,
    alive: Arc<AtomicBool>,
    /// Set when the pool killed it on purpose, so its exit is not counted as a crash.
    killed: Arc<AtomicBool>,
}

impl Proc {
    fn kill(&self) {
        self.killed.store(true, Ordering::SeqCst);
        self.alive.store(false, Ordering::SeqCst);
        kill_group(self.pid);
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if self.alive.load(Ordering::SeqCst) {
            self.kill();
        }
    }
}

#[derive(Default)]
struct Crashes {
    in_a_row: u32,
    last: Option<Instant>,
}

struct Worker {
    spec: WorkerSpec,
    /// The running child, if any. Async lock: held across the restart backoff and the spawn, so one caller starts it.
    slot: tokio::sync::Mutex<Option<Arc<Proc>>>,
    crashes: Mutex<Crashes>,
}

pub struct WorkerPool {
    workers: Mutex<HashMap<String, Arc<Worker>>>,
    config: PoolConfig,
    next_id: AtomicU64,
}

impl WorkerPool {
    pub fn new(specs: impl IntoIterator<Item = WorkerSpec>) -> Self {
        Self::with_config(specs, PoolConfig::default())
    }

    pub fn with_config(specs: impl IntoIterator<Item = WorkerSpec>, config: PoolConfig) -> Self {
        let pool = Self {
            workers: Mutex::new(HashMap::new()),
            config,
            next_id: AtomicU64::new(1),
        };
        for s in specs {
            pool.register(s);
        }
        pool
    }

    /// Add or replace a worker kind. A running child of the old spec is killed.
    pub fn register(&self, spec: WorkerSpec) {
        let w = Arc::new(Worker {
            spec: spec.clone(),
            slot: tokio::sync::Mutex::new(None),
            crashes: Mutex::new(Crashes::default()),
        });
        let old = lock(&self.workers).insert(spec.name, w);
        if let Some(old) = old {
            kill_worker(&old);
        }
    }

    /// The configured worker names.
    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = lock(&self.workers).keys().cloned().collect();
        v.sort();
        v
    }

    /// The pid of the worker's running child, if one runs (for diagnostics and tests).
    pub async fn pid(&self, worker: &str) -> Option<u32> {
        let w = lock(&self.workers).get(worker).cloned()?;
        let slot = w.slot.lock().await;
        slot.as_ref()
            .filter(|p| p.alive.load(Ordering::SeqCst))
            .and_then(|p| p.pid)
    }

    fn backoff(&self, c: &Crashes) -> Duration {
        let Some(last) = c.last else {
            return Duration::ZERO;
        };
        if c.in_a_row == 0 {
            return Duration::ZERO;
        }
        let factor = 2u32.saturating_pow(c.in_a_row.saturating_sub(1).min(16));
        let wait = self
            .config
            .backoff_base
            .saturating_mul(factor)
            .min(self.config.backoff_max);
        wait.saturating_sub(last.elapsed())
    }

    /// The worker's live child, started (after any backoff) when there is none.
    async fn acquire(&self, w: &Arc<Worker>) -> Result<Arc<Proc>> {
        let mut slot = w.slot.lock().await;
        if let Some(p) = slot.as_ref().filter(|p| p.alive.load(Ordering::SeqCst)) {
            return Ok(p.clone());
        }
        let wait = self.backoff(&lock(&w.crashes));
        if !wait.is_zero() {
            tracing::info!(worker = %w.spec.name, ?wait, "restarting a crashed worker after backoff");
            tokio::time::sleep(wait).await;
        }
        let p = Arc::new(spawn(w)?);
        *slot = Some(p.clone());
        Ok(p)
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        for w in lock(&self.workers).values() {
            kill_worker(w);
        }
    }
}

fn kill_worker(w: &Worker) {
    if let Ok(slot) = w.slot.try_lock()
        && let Some(p) = slot.as_ref()
    {
        p.kill();
    }
    // A slot locked right now belongs to a caller mid-spawn; its Proc is killed when its last Arc drops.
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn spawn(w: &Arc<Worker>) -> Result<Proc> {
    let name = w.spec.name.clone();
    let Some((program, args)) = w.spec.command.split_first() else {
        return Err(WorkerError::Unavailable(
            name,
            "its command is empty".into(),
        ));
    };
    let mut cmd = command(program, args);
    cmd.stdin(Stdio::piped());
    if let Some(cwd) = &w.spec.cwd {
        cmd.current_dir(cwd);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| WorkerError::Unavailable(name.clone(), spawn_failure(program, &e)))?;
    let pid = child.id();
    let stdin = child.stdin.take().expect("stdin is piped");
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    tracing::info!(worker = %name, ?pid, "worker started");

    let pending: Arc<Pending> = Arc::new(Mutex::new(PendingState::Open(HashMap::new())));
    let alive = Arc::new(AtomicBool::new(true));
    let killed = Arc::new(AtomicBool::new(false));
    let tail: Arc<Mutex<VecDeque<String>>> = Arc::default();

    let (n, t) = (name.clone(), tail.clone());
    let stderr_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            tracing::info!(target: "physical_workers::stderr", worker = %n, "{line}");
            let mut t = lock(&t);
            if t.len() == STDERR_TAIL {
                t.pop_front();
            }
            t.push_back(line);
        }
    });

    tokio::spawn(read_replies(ReaderCtx {
        name,
        child,
        stdout: BufReader::new(stdout),
        pending: pending.clone(),
        alive: alive.clone(),
        killed: killed.clone(),
        tail,
        stderr_task,
        worker: Arc::downgrade(w),
    }));

    Ok(Proc {
        pid,
        stdin: tokio::sync::Mutex::new(stdin),
        pending,
        alive,
        killed,
    })
}

struct ReaderCtx {
    name: String,
    child: Child,
    stdout: BufReader<tokio::process::ChildStdout>,
    pending: Arc<Pending>,
    alive: Arc<AtomicBool>,
    killed: Arc<AtomicBool>,
    tail: Arc<Mutex<VecDeque<String>>>,
    stderr_task: tokio::task::JoinHandle<()>,
    worker: Weak<Worker>,
}

/// Matches reply lines to callers until stdout closes, then reaps the child and fails whatever is still waiting.
async fn read_replies(mut cx: ReaderCtx) {
    let mut lines = (&mut cx.stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            tracing::warn!(worker = %cx.name, "worker wrote a line that is not JSON: {line}");
            continue;
        };
        let Some(id) = v.get("id").and_then(Value::as_u64) else {
            tracing::warn!(worker = %cx.name, "worker reply without an id: {line}");
            continue;
        };
        let reply = match v.get("error").filter(|e| !e.is_null()) {
            Some(Value::String(s)) => Err(WorkerError::Reported(s.clone())),
            Some(e) => Err(WorkerError::Reported(e.to_string())),
            None => {
                if let Some(w) = cx.worker.upgrade() {
                    lock(&w.crashes).in_a_row = 0;
                }
                Ok(v.get("result").cloned().unwrap_or(Value::Null))
            }
        };
        let tx = match &mut *lock(&cx.pending) {
            PendingState::Open(map) => map.remove(&id),
            PendingState::Closed(_) => None,
        };
        match tx {
            Some(tx) => {
                let _ = tx.send(reply);
            }
            None => tracing::warn!(worker = %cx.name, id, "reply for no waiting call (timed out?)"),
        }
    }
    // stdout closed: the worker is gone or going. Make sure of it, then reap it.
    cx.alive.store(false, Ordering::SeqCst);
    kill_group(cx.child.id());
    let status = cx.child.wait().await;
    let _ = tokio::time::timeout(Duration::from_secs(1), cx.stderr_task).await;
    let killed = cx.killed.load(Ordering::SeqCst);
    let status = status.map_or_else(|e| format!("unknown status ({e})"), |s| s.to_string());
    let why = if killed {
        format!("worker {} was killed after a call timed out", cx.name)
    } else {
        if let Some(w) = cx.worker.upgrade() {
            let mut c = lock(&w.crashes);
            c.in_a_row += 1;
            c.last = Some(Instant::now());
        }
        let tail: Vec<String> = lock(&cx.tail).iter().cloned().collect();
        if tail.is_empty() {
            format!("worker {} exited ({status})", cx.name)
        } else {
            format!(
                "worker {} exited ({status}); last stderr: {}",
                cx.name,
                tail.join(" | ")
            )
        }
    };
    if killed {
        tracing::info!(worker = %cx.name, "{why}");
    } else {
        tracing::warn!(worker = %cx.name, "{why}");
    }
    let waiting =
        match std::mem::replace(&mut *lock(&cx.pending), PendingState::Closed(why.clone())) {
            PendingState::Open(map) => map,
            PendingState::Closed(_) => HashMap::new(),
        };
    for (_, tx) in waiting {
        let _ = tx.send(Err(WorkerError::Crashed(why.clone())));
    }
}

#[async_trait]
impl WorkerCaller for WorkerPool {
    async fn call(
        &self,
        worker: &str,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let deadline = tokio::time::Instant::now() + timeout;
        let found = lock(&self.workers).get(worker).cloned();
        let w = found.ok_or_else(|| {
            WorkerError::Unavailable(
                worker.to_owned(),
                format!(
                    "no worker by that name is configured (configured: {})",
                    self.names().join(", ")
                ),
            )
        })?;
        let proc = tokio::time::timeout_at(deadline, self.acquire(&w))
            .await
            .map_err(|_| WorkerError::Timeout(timeout))??;

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        match &mut *lock(&proc.pending) {
            PendingState::Open(map) => {
                map.insert(id, tx);
            }
            PendingState::Closed(why) => {
                return Err(WorkerError::Crashed(why.clone()));
            }
        }
        let mut line = json!({"id": id, "method": method, "params": params}).to_string();
        line.push('\n');
        let written = tokio::time::timeout_at(deadline, async {
            let mut stdin = proc.stdin.lock().await;
            stdin.write_all(line.as_bytes()).await?;
            stdin.flush().await
        })
        .await;
        match written {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if let PendingState::Open(map) = &mut *lock(&proc.pending) {
                    map.remove(&id);
                }
                return Err(WorkerError::Crashed(format!(
                    "could not send the request to worker {worker}: {e}"
                )));
            }
            Err(_) => {
                if let PendingState::Open(map) = &mut *lock(&proc.pending) {
                    map.remove(&id);
                }
                proc.kill();
                return Err(WorkerError::Timeout(timeout));
            }
        }

        match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => Err(WorkerError::Crashed(format!(
                "worker {worker} went away without replying"
            ))),
            Err(_) => {
                if let PendingState::Open(map) = &mut *lock(&proc.pending) {
                    map.remove(&id);
                }
                tracing::warn!(
                    worker,
                    method,
                    ?timeout,
                    "call timed out; killing the worker"
                );
                proc.kill();
                Err(WorkerError::Timeout(timeout))
            }
        }
    }
}
