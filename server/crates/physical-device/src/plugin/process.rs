//! One running plugin process and its JSON-lines conversation.

use super::PluginConfig;
use super::protocol::{Incoming, WireStatus, parse_line};
use crate::util::lock;
use crate::{DeviceError, Result};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Notify, oneshot, watch};

type Reply = Result<Value>;
/// `None` once the process is gone: nothing may wait for an answer that can never come.
type Pending = Arc<Mutex<Option<HashMap<u64, oneshot::Sender<Reply>>>>>;

/// Called with every unsolicited status event a plugin pushes.
pub(crate) type EventSink = Arc<dyn Fn(WireStatus) + Send + Sync>;

/// A live plugin process. Dropping it kills the process.
pub(crate) struct Conn {
    stdin: tokio::sync::Mutex<ChildStdin>,
    pending: Pending,
    next_id: AtomicU64,
    kill: Arc<Notify>,
    closed: watch::Receiver<bool>,
}

/// Fails every waiting call and refuses new ones.
fn close_pending(pending: &Pending, why: &str) {
    let waiting = lock(pending).take();
    for (_, tx) in waiting.into_iter().flatten() {
        let _ = tx.send(Err(DeviceError::Unreachable(why.to_string())));
    }
}

impl Conn {
    /// Starts the process. Returns `Unreachable` if it cannot be started.
    pub fn spawn(config: &PluginConfig, on_event: EventSink) -> Result<Arc<Conn>> {
        let (program, args) = config
            .command
            .split_first()
            .ok_or_else(|| DeviceError::Other("plugin command is empty".into()))?;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .envs(&config.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = &config.working_dir {
            cmd.current_dir(dir);
        }
        let mut child: Child = cmd
            .spawn()
            .map_err(|e| DeviceError::Unreachable(format!("cannot start plugin {program}: {e}")))?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(DeviceError::Other("plugin pipes unavailable".into()));
        };

        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        let kill = Arc::new(Notify::new());
        let (closed_tx, closed_rx) = watch::channel(false);
        let name = program.clone();

        // stdout: responses and events.
        {
            let pending = pending.clone();
            let kill = kill.clone();
            let name = name.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                loop {
                    match lines.next_line().await {
                        Ok(Some(line)) => {
                            if line.trim().is_empty() {
                                continue;
                            }
                            match parse_line(&line) {
                                Ok(Incoming::Response { id, result }) => {
                                    let tx = lock(&pending).as_mut().and_then(|m| m.remove(&id));
                                    if let Some(tx) = tx {
                                        let _ = tx.send(result);
                                    }
                                }
                                Ok(Incoming::Status(status)) => on_event(status),
                                Ok(Incoming::Ignored) => {}
                                Err(why) => {
                                    tracing::warn!(plugin = %name, %why, line = %line, "ignoring plugin stdout line")
                                }
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            tracing::warn!(plugin = %name, error = %e, "plugin stdout failed");
                            break;
                        }
                    }
                }
                // stdout closed: a plugin that cannot answer is not worth keeping.
                close_pending(&pending, "plugin closed its output");
                kill.notify_one();
            });
        }

        // stderr: the plugin's own log.
        {
            let name = name.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(plugin = %name, "{line}");
                }
            });
        }

        // The owner of the child: waits for it, or kills it when asked (timeout, drop).
        {
            let pending = pending.clone();
            let kill = kill.clone();
            tokio::spawn(async move {
                tokio::select! {
                    status = child.wait() => {
                        tracing::warn!(plugin = %name, ?status, "plugin process exited");
                    }
                    _ = kill.notified() => {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                    }
                }
                close_pending(&pending, "plugin process exited");
                let _ = closed_tx.send(true);
            });
        }

        Ok(Arc::new(Conn {
            stdin: tokio::sync::Mutex::new(stdin),
            pending,
            next_id: AtomicU64::new(0),
            kill,
            closed: closed_rx,
        }))
    }

    /// One request and its response. A call that does not finish in `timeout` kills the plugin (it is
    /// hung, and a wedged process must not stay in service) and returns `Unreachable`.
    pub async fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = oneshot::channel();
        match lock(&self.pending).as_mut() {
            Some(map) => {
                map.insert(id, tx);
            }
            None => return Err(DeviceError::Unreachable("plugin is not running".into())),
        }
        let mut line = serde_json::to_vec(&json!({"id": id, "method": method, "params": params}))
            .map_err(|e| DeviceError::Other(format!("cannot encode request: {e}")))?;
        line.push(b'\n');

        let exchange = async {
            {
                let mut stdin = self.stdin.lock().await;
                stdin.write_all(&line).await?;
                stdin.flush().await?;
            }
            Ok::<_, std::io::Error>(rx.await)
        };
        match tokio::time::timeout(timeout, exchange).await {
            Ok(Ok(Ok(reply))) => reply,
            Ok(Ok(Err(_))) => Err(DeviceError::Unreachable("plugin process exited".into())),
            Ok(Err(io)) => {
                self.forget(id);
                self.kill.notify_one();
                Err(DeviceError::Unreachable(format!(
                    "cannot write to plugin: {io}"
                )))
            }
            Err(_) => {
                self.forget(id);
                self.kill.notify_one();
                Err(DeviceError::Unreachable(format!(
                    "plugin did not answer `{method}` within {timeout:?}; restarting it"
                )))
            }
        }
    }

    fn forget(&self, id: u64) {
        if let Some(map) = lock(&self.pending).as_mut() {
            map.remove(&id);
        }
    }

    /// Resolves when the process is gone.
    pub async fn wait_closed(&self) {
        let mut rx = self.closed.clone();
        let _ = rx.wait_for(|closed| *closed).await;
    }

    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        // The child is owned by a task; ask it to kill the process.
        self.kill.notify_one();
    }
}
