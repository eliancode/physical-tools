//! The session: one task owns the MQTT connection, reconnects with backoff, registers, and correlates requests
//! with replies by id. Everything else talks to it through [`Core::call`].
//!
//! Protocol (from `printer.py`): connect, subscribe to `elegoo/<sn>/<client_id>/api_response` and
//! `elegoo/<sn>/<request_id>/register_response`, publish `{"client_id","request_id"}` on
//! `elegoo/<sn>/api_register`, wait for `{"error":"ok"}`, then send `{"id","method","params"}` on
//! `elegoo/<sn>/<client_id>/api_request` and read `{"id","result"}` from `api_response`.

use crate::codes::{as_i64, error_text};
use crate::discovery;
use crate::mqtt::{ConnectError, Incoming, MqttConn, MqttConnector};
use physical_device::DeviceError;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Timings, all overridable in tests.
#[derive(Clone, Debug)]
pub(crate) struct Timings {
    pub request_timeout: Duration,
    pub poll_interval: Duration,
    pub register_timeout: Duration,
    pub discovery_timeout: Duration,
    pub backoff_initial: Duration,
    pub backoff_max: Duration,
    /// How long `connect` waits for the first connection attempt to settle before returning anyway.
    pub first_attempt_wait: Duration,
    /// How long to wait for the SUBACKs before registering anyway.
    pub suback_grace: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(10),
            poll_interval: Duration::from_secs(3),
            register_timeout: Duration::from_secs(10),
            discovery_timeout: Duration::from_secs(2),
            backoff_initial: Duration::from_secs(1),
            backoff_max: Duration::from_secs(30),
            first_attempt_wait: Duration::from_secs(3),
            suback_grace: Duration::from_secs(1),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Link {
    /// The first attempt is still running.
    Starting,
    /// Connected and registered.
    Up,
    /// Not connected: why, and whether the printer itself said no (a rejected access code) rather than being
    /// out of reach.
    Down { why: String, refused: bool },
}

/// How one session ended.
struct Ended {
    why: String,
    refused: bool,
}

impl From<String> for Ended {
    fn from(why: String) -> Self {
        Self {
            why,
            refused: false,
        }
    }
}

struct Cmd {
    method: u32,
    params: Value,
    reply: oneshot::Sender<Value>,
}

/// Handle to the session task.
pub(crate) struct Core {
    cmd_tx: mpsc::Sender<Cmd>,
    link: watch::Receiver<Link>,
    request_timeout: Duration,
}

pub(crate) struct ActorParams {
    pub connector: Arc<dyn MqttConnector>,
    pub host: String,
    pub discovery_port: u16,
    /// Known serial, else discovered on the first connection attempt.
    pub serial: Option<String>,
    pub timings: Timings,
}

pub(crate) fn spawn(params: ActorParams, cancel: CancellationToken) -> Core {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let (link_tx, link) = watch::channel(Link::Starting);
    let request_timeout = params.timings.request_timeout;
    let actor = Actor {
        p: params,
        link: link_tx,
        was_up: false,
    };
    tokio::spawn(actor.run(cmd_rx, cancel));
    Core {
        cmd_tx,
        link,
        request_timeout,
    }
}

impl Core {
    pub fn link(&self) -> watch::Receiver<Link> {
        self.link.clone()
    }

    /// Send one request and wait for its reply. Errors: `Unreachable` when the printer is not connected, does
    /// not answer in time, or the connection drops; `Refused` when it answers with a non-zero `error_code`.
    pub async fn call(&self, method: u32, params: Value) -> Result<Value, DeviceError> {
        let link = self.link.borrow().clone();
        match link {
            Link::Up => {}
            Link::Starting => {
                return Err(DeviceError::Unreachable(
                    "still connecting to the printer".into(),
                ));
            }
            Link::Down {
                why,
                refused: false,
            } => return Err(DeviceError::Unreachable(why)),
            Link::Down { why, refused: true } => return Err(DeviceError::Refused(why)),
        }
        let (reply, answer) = oneshot::channel();
        self.cmd_tx
            .send(Cmd {
                method,
                params,
                reply,
            })
            .await
            .map_err(|_| DeviceError::Unreachable("the driver has stopped".into()))?;
        let result = match tokio::time::timeout(self.request_timeout, answer).await {
            Err(_) => {
                return Err(DeviceError::Unreachable(format!(
                    "the printer did not answer method {method} within {:?}",
                    self.request_timeout
                )));
            }
            Ok(Err(_)) => {
                return Err(DeviceError::Unreachable(
                    "the connection to the printer was lost before it answered".into(),
                ));
            }
            Ok(Ok(v)) => v,
        };
        let code = result.get("error_code").and_then(as_i64).unwrap_or(0);
        if code != 0 {
            return Err(DeviceError::Refused(format!(
                "the printer answered method {method} with error {code} ({})",
                error_text(code)
            )));
        }
        Ok(result)
    }
}

struct Actor {
    p: ActorParams,
    link: watch::Sender<Link>,
    /// The current attempt reached `Up`.
    was_up: bool,
}

/// `0cli` + 6 hex, 10 chars (the format ElegooSlicer's web page uses); request id 16 hex.
fn random_hex(n: usize) -> String {
    let s = uuid::Uuid::now_v7().simple().to_string();
    s[s.len() - n..].to_string()
}

impl Actor {
    async fn run(mut self, mut rx: mpsc::Receiver<Cmd>, cancel: CancellationToken) {
        let mut delay = self.p.timings.backoff_initial;
        loop {
            self.was_up = false;
            let ended = tokio::select! {
                _ = cancel.cancelled() => return,
                r = self.session(&mut rx) => r,
            };
            // Loud when a working link drops; quiet while an off printer keeps not answering.
            if self.was_up {
                tracing::warn!(host = %self.p.host, "printer link down: {}", ended.why);
            } else {
                tracing::debug!(host = %self.p.host, "printer not reachable: {}", ended.why);
            }
            self.link.send_replace(Link::Down {
                why: ended.why,
                refused: ended.refused,
            });
            if self.was_up {
                delay = self.p.timings.backoff_initial;
            }
            // Wait out the backoff, answering requests that arrive meanwhile.
            let until = Instant::now() + delay;
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep_until(until) => break,
                    cmd = rx.recv() => match cmd {
                        Some(_) => {} // dropping it makes the caller see "connection lost"; `call` checks the link first
                        None => return,
                    },
                }
            }
            delay = (delay * 2).min(self.p.timings.backoff_max);
        }
    }

    /// One connection, from connecting to its end. Returns why it ended.
    async fn session(&mut self, rx: &mut mpsc::Receiver<Cmd>) -> Ended {
        if self.p.serial.is_none() {
            match discovery::probe_serial(
                &self.p.host,
                self.p.discovery_port,
                self.p.timings.discovery_timeout,
            )
            .await
            {
                Ok(sn) => self.p.serial = Some(sn),
                Err(e) => return e.into(),
            }
        }
        let sn = self.p.serial.clone().unwrap_or_default();
        let client_id = format!("0cli{}", random_hex(6));
        let request_id = random_hex(16);

        let mut conn = match self.p.connector.connect(&client_id).await {
            Ok(c) => c,
            Err(ConnectError::Refused(why)) => return Ended { why, refused: true },
            Err(ConnectError::Unreachable(e)) => return e.into(),
        };
        let base = format!("elegoo/{sn}");
        let topic_response = format!("{base}/{client_id}/api_response");
        let topic_request = format!("{base}/{client_id}/api_request");
        if let Err(e) = self
            .register(&mut *conn, &base, &topic_response, &client_id, &request_id)
            .await
        {
            return e.into();
        }
        self.was_up = true;
        self.link.send_replace(Link::Up);
        tracing::info!(host = %self.p.host, "printer link up");

        let mut pending: HashMap<i64, oneshot::Sender<Value>> = HashMap::new();
        let mut next_id = i64::from(u32::from_str_radix(&random_hex(5), 16).unwrap_or(1)) + 1;
        let mut sweep = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                cmd = rx.recv() => {
                    let Some(cmd) = cmd else { return String::from("the driver has stopped").into() };
                    if cmd.reply.is_closed() {
                        continue; // the caller already gave up
                    }
                    next_id += 1;
                    let body = json!({"id": next_id, "method": cmd.method, "params": cmd.params});
                    if let Err(e) = conn.publish(&topic_request, body.to_string().into_bytes()).await {
                        return format!("could not send to the printer: {e}").into();
                    }
                    pending.insert(next_id, cmd.reply);
                }
                ev = conn.next() => match ev {
                    Incoming::Message { topic, payload } if topic == topic_response => {
                        if let Ok(v) = serde_json::from_slice::<Value>(&payload)
                            && let (Some(id), Some(result)) = (v.get("id").and_then(as_i64), v.get("result"))
                            && let Some(tx) = pending.remove(&id)
                        {
                            let result = if result.is_object() { result.clone() } else { json!({"value": result}) };
                            let _ = tx.send(result);
                        }
                    }
                    Incoming::Message { .. } | Incoming::SubAck => {}
                    Incoming::Closed(e) => return format!("connection to the printer lost: {e}").into(),
                },
                _ = sweep.tick() => pending.retain(|_, tx| !tx.is_closed()),
            }
        }
    }

    async fn register(
        &self,
        conn: &mut dyn MqttConn,
        base: &str,
        topic_response: &str,
        client_id: &str,
        request_id: &str,
    ) -> Result<(), String> {
        let topic_register_response = format!("{base}/{request_id}/register_response");
        conn.subscribe(topic_response)
            .await
            .map_err(|e| format!("could not subscribe: {e}"))?;
        conn.subscribe(&topic_register_response)
            .await
            .map_err(|e| format!("could not subscribe: {e}"))?;
        let register = json!({"client_id": client_id, "request_id": request_id})
            .to_string()
            .into_bytes();

        let t = &self.p.timings;
        let deadline = Instant::now() + t.register_timeout;
        let grace = Instant::now() + t.suback_grace;
        let (mut acks, mut sent) = (0, false);
        loop {
            // Register once both subscriptions are acknowledged (or after a grace period), so the reply is not lost.
            let wake = if sent { deadline } else { grace.min(deadline) };
            let ev = tokio::select! {
                ev = conn.next() => ev,
                _ = tokio::time::sleep_until(wake) => {
                    if !sent && Instant::now() < deadline {
                        conn.publish(&format!("{base}/api_register"), register.clone())
                            .await
                            .map_err(|e| format!("could not register: {e}"))?;
                        sent = true;
                        continue;
                    }
                    return Err(format!(
                        "the printer did not answer registration within {:?}",
                        t.register_timeout
                    ));
                }
            };
            match ev {
                Incoming::SubAck => {
                    acks += 1;
                    if acks >= 2 && !sent {
                        conn.publish(&format!("{base}/api_register"), register.clone())
                            .await
                            .map_err(|e| format!("could not register: {e}"))?;
                        sent = true;
                    }
                }
                Incoming::Message { topic, payload } if topic == topic_register_response => {
                    let v: Value = serde_json::from_slice(&payload).unwrap_or(Value::Null);
                    return match v.get("error").and_then(Value::as_str) {
                        Some("ok") => Ok(()),
                        other => {
                            let why = other.unwrap_or("no error field");
                            let hint = if why.contains("many") {
                                " (close other apps connected to the printer)"
                            } else {
                                ""
                            };
                            Err(format!("the printer refused registration: {why}{hint}"))
                        }
                    };
                }
                Incoming::Message { .. } => {}
                Incoming::Closed(e) => return Err(format!("connection to the printer lost: {e}")),
            }
        }
    }
}
