//! `GET /v1/stream?after=<seq>`: the event log as a WebSocket.
//!
//! Every logged row with `seq > after` is sent once, in order, as `StreamMessage::Event`: first the stored rows
//! (read in pages), then the live ones. Device status ticks (live only, never logged) are interleaved as
//! `StreamMessage::DeviceStatus`.
//!
//! No gaps and no duplicates at the handover: the live subscription is taken *before* the first page is read, and
//! the live phase only forwards a row whose `seq` is exactly `last + 1`. A row at or below `last` was already sent
//! during replay (skipped); a row further ahead means a row was missed (read from the log to fill the hole first).
//! If the client is too slow for the live feed, it gets `Lagged` and the socket closes: it reconnects with the
//! `seq` of the last row it handled and the log catches it up.

use super::types::StreamQuery;
use crate::error::{ApiFailure, ApiResult};
use crate::extract::ApiQuery;
use crate::state::AppState;
use axum::extract::State;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use physical_types::api::v1::StreamMessage;
use physical_types::device::DeviceStatus;
use physical_types::event::Event;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinSet;

/// Rows read from the log per page while replaying.
const PAGE: usize = 500;
const HEARTBEAT: Duration = Duration::from_secs(30);
/// WebSocket close code "try again later".
const CLOSE_TRY_AGAIN: u16 = 1013;
const CLOSE_GOING_AWAY: u16 = 1001;

pub async fn stream(
    State(s): State<AppState>,
    ApiQuery(q): ApiQuery<StreamQuery>,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> ApiResult<Response> {
    if q.after < 0 {
        return Err(ApiFailure::unprocessable(
            "invalid_query",
            "`after` cannot be negative",
        ));
    }
    let ws = ws.map_err(|r| {
        ApiFailure::new(
            r.status(),
            "websocket_required",
            "this route is a WebSocket; connect with an upgrade request",
        )
    })?;
    let after = q.after;
    Ok(ws.on_upgrade(move |socket| serve(s, socket, after)))
}

/// The socket is gone (or the message could not be built); stop serving it.
struct Gone;

async fn send(socket: &mut WebSocket, msg: &StreamMessage) -> Result<(), Gone> {
    let text = serde_json::to_string(msg).map_err(|e| {
        tracing::error!(error = %e, "stream message did not serialize");
        Gone
    })?;
    socket
        .send(Message::Text(text.into()))
        .await
        .map_err(|_| Gone)
}

async fn close(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
}

/// Send every logged row after `*last` (in pages) and advance `*last`.
async fn catch_up(s: &AppState, socket: &mut WebSocket, last: &mut i64) -> Result<(), Gone> {
    loop {
        let before = *last;
        let rows = match s.events.read_all(*last, PAGE).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::error!(error = %e, "stream: reading the log failed");
                close(socket, 1011, "the event log could not be read").await;
                return Err(Gone);
            }
        };
        for row in &rows {
            if row.seq <= *last {
                continue;
            }
            *last = row.seq;
            if matches!(row.event, Event::Unknown { .. }) {
                tracing::debug!(seq = row.seq, "stream: skipping unknown event type");
                continue;
            }
            send(socket, &StreamMessage::Event { event: row.clone() }).await?;
        }
        if rows.is_empty() || *last == before {
            return Ok(());
        }
    }
}

async fn serve(s: AppState, mut socket: WebSocket, after: i64) {
    // Subscribe first: whatever is appended while we replay is waiting in `live`.
    let mut live = s.events.subscribe();

    // One forwarding task per device; dropping the set aborts them when the socket ends.
    let (tick_tx, mut ticks) = mpsc::channel::<DeviceStatus>(64);
    let mut forwarders = JoinSet::new();
    for dev in s.devices.list() {
        let mut rx = dev.subscribe();
        let tx = tick_tx.clone();
        forwarders.spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(status) => {
                        if tx.send(status).await.is_err() {
                            break;
                        }
                    }
                    // Ticks are live-only: dropping some is fine, the next one replaces them.
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }
    drop(tick_tx);
    let mut ticks_open = true;

    let mut last = after;
    if catch_up(&s, &mut socket, &mut last).await.is_err() {
        return;
    }

    let mut heartbeat = tokio::time::interval(HEARTBEAT);
    heartbeat.tick().await;

    loop {
        tokio::select! {
            _ = s.shutdown.cancelled() => {
                close(&mut socket, CLOSE_GOING_AWAY, "server shutting down").await;
                return;
            }
            incoming = socket.recv() => match incoming {
                // The client only listens; anything but a close is ignored (pongs answer our pings).
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                Some(Ok(_)) => {}
            },
            row = live.recv() => match row {
                Ok(row) if row.seq <= last => {}
                Ok(row) if row.seq == last + 1 => {
                    last = row.seq;
                    if matches!(row.event, Event::Unknown { .. }) {
                        tracing::debug!(seq = row.seq, "stream: skipping unknown event type");
                    } else if send(&mut socket, &StreamMessage::Event { event: row }).await.is_err() {
                        return;
                    }
                }
                // A hole: take the missing rows (and this one) from the log, in order.
                Ok(_) => {
                    if catch_up(&s, &mut socket, &mut last).await.is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    let _ = send(&mut socket, &StreamMessage::Lagged { missed }).await;
                    close(&mut socket, CLOSE_TRY_AGAIN, "lagged").await;
                    return;
                }
                Err(broadcast::error::RecvError::Closed) => {
                    close(&mut socket, CLOSE_GOING_AWAY, "server shutting down").await;
                    return;
                }
            },
            tick = ticks.recv(), if ticks_open => match tick {
                Some(status) => {
                    if send(&mut socket, &StreamMessage::DeviceStatus { status }).await.is_err() {
                        return;
                    }
                }
                None => ticks_open = false,
            },
            _ = heartbeat.tick() => {
                if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                    return;
                }
            }
        }
    }
}
