//! `GET /v1/stream` over a real listener: replay, the replay/live handover, hole filling, lag and device ticks.

use super::*;
use futures::StreamExt;
use physical_store::EventStore;
use physical_types::StreamId;
use physical_types::device::PrinterState;
use physical_types::event::Event;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message as WsMessage;

type Client =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const WAIT: Duration = Duration::from_secs(5);

async fn serve(h: &Harness) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = h.app.clone();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("ws://{addr}")
}

async fn connect(base: &str, after: i64) -> Client {
    let (ws, _) = tokio_tungstenite::connect_async(format!("{base}/v1/stream?after={after}"))
        .await
        .unwrap();
    ws
}

/// The next JSON message, skipping pings. `None` when the socket closed.
async fn next(ws: &mut Client) -> Option<Value> {
    loop {
        let msg = tokio::time::timeout(WAIT, ws.next())
            .await
            .expect("timed out waiting for a stream message")?;
        match msg {
            Ok(WsMessage::Text(t)) => return Some(serde_json::from_str(&t).unwrap()),
            Ok(WsMessage::Close(_)) | Err(_) => return None,
            Ok(_) => continue,
        }
    }
}

async fn next_seq(ws: &mut Client) -> i64 {
    let v = next(ws).await.expect("socket closed");
    assert_eq!(v["type"], "event", "{v}");
    v["event"]["seq"].as_i64().unwrap()
}

async fn log(h: &Harness, n: usize) {
    let events = (0..n)
        .map(|i| Event::ServerStarted {
            version: format!("{i}"),
        })
        .collect();
    h.fakes
        .events
        .append(&StreamId::Server, events)
        .await
        .unwrap();
}

#[tokio::test]
async fn replays_from_after_then_goes_live() {
    let h = Harness::new();
    log(&h, 3).await;
    let base = serve(&h).await;
    let mut ws = connect(&base, 1).await;
    assert_eq!(next_seq(&mut ws).await, 2);
    assert_eq!(next_seq(&mut ws).await, 3);
    log(&h, 2).await;
    assert_eq!(next_seq(&mut ws).await, 4);
    assert_eq!(next_seq(&mut ws).await, 5);
}

#[tokio::test]
async fn replays_in_pages_beyond_one_page() {
    let h = Harness::new();
    log(&h, 1234).await;
    let base = serve(&h).await;
    let mut ws = connect(&base, 0).await;
    for want in 1..=1234 {
        assert_eq!(next_seq(&mut ws).await, want);
    }
    log(&h, 1).await;
    assert_eq!(next_seq(&mut ws).await, 1235);
}

/// Rows are appended while the client connects and replays: every seq arrives exactly once, in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_gaps_or_duplicates_at_the_handover() {
    let h = Harness::new();
    log(&h, 300).await;
    let base = serve(&h).await;
    let events = h.fakes.events.clone();
    let writer = tokio::spawn(async move {
        for i in 0..700 {
            events
                .append(
                    &StreamId::Server,
                    vec![Event::ServerStarted {
                        version: format!("w{i}"),
                    }],
                )
                .await
                .unwrap();
            if i % 50 == 0 {
                tokio::task::yield_now().await;
            }
        }
    });
    let mut ws = connect(&base, 0).await;
    for want in 1..=1000 {
        assert_eq!(next_seq(&mut ws).await, want);
    }
    writer.await.unwrap();
}

#[tokio::test]
async fn a_row_missed_by_the_live_feed_is_filled_from_the_log() {
    let h = Harness::new();
    log(&h, 1).await;
    let base = serve(&h).await;
    let mut ws = connect(&base, 0).await;
    assert_eq!(next_seq(&mut ws).await, 1);
    h.fakes.events.append_unbroadcast(
        &StreamId::Server,
        Event::ServerStarted {
            version: "quiet".into(),
        },
    );
    log(&h, 1).await;
    assert_eq!(next_seq(&mut ws).await, 2);
    assert_eq!(next_seq(&mut ws).await, 3);
}

#[tokio::test]
async fn a_lagging_client_is_told_and_disconnected() {
    // Current-thread runtime: one `append` of many rows runs to completion before the server task looks at its
    // live feed, so a 4-slot feed is guaranteed to overflow.
    let h = Harness::with_store(FakeEventStore::with_capacity(4));
    log(&h, 1).await;
    let base = serve(&h).await;
    let mut ws = connect(&base, 0).await;
    assert_eq!(next_seq(&mut ws).await, 1);
    log(&h, 50).await;
    let v = next(&mut ws).await.expect("expected a lagged message");
    assert_eq!(v["type"], "lagged", "{v}");
    assert!(v["missed"].as_u64().unwrap() > 0);
    assert!(
        next(&mut ws).await.is_none(),
        "the socket should close after lagged"
    );
}

#[tokio::test]
async fn device_ticks_are_sent_live() {
    let h = Harness::new();
    log(&h, 1).await;
    let base = serve(&h).await;
    let mut ws = connect(&base, 0).await;
    // Once the replayed row arrives the server is live and subscribed to the printer.
    assert_eq!(next_seq(&mut ws).await, 1);
    h.fakes
        .printer
        .set_state(PrinterState::Printing, Some(0.25));
    let v = next(&mut ws).await.unwrap();
    assert_eq!(v["type"], "device_status", "{v}");
    assert_eq!(v["status"]["device_id"], "printer1");
    assert_eq!(v["status"]["state"], "printing");
}

#[tokio::test]
async fn shutdown_closes_open_streams() {
    let h = Harness::new();
    log(&h, 1).await;
    let base = serve(&h).await;
    let mut ws = connect(&base, 0).await;
    assert_eq!(next_seq(&mut ws).await, 1);
    h.state.shutdown.cancel();
    assert!(next(&mut ws).await.is_none());
}

#[tokio::test]
async fn bad_stream_requests_get_json_errors() {
    let h = Harness::new();
    h.get("/v1/stream?after=-3")
        .await
        .assert_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_query");
    let r = h.get("/v1/stream").await;
    assert!(r.status.is_client_error());
    assert_eq!(r.json()["code"], "websocket_required");
}

#[tokio::test]
async fn unknown_events_are_skipped_without_dropping_the_stream() {
    let h = Harness::new();
    log(&h, 1).await;
    h.fakes
        .events
        .append(
            &StreamId::Server,
            vec![Event::Unknown {
                type_name: "from_the_future".into(),
                v: 2,
                data: serde_json::json!({"type": "from_the_future"}),
            }],
        )
        .await
        .unwrap();
    log(&h, 1).await;
    let base = serve(&h).await;
    let mut ws = connect(&base, 0).await;
    assert_eq!(next_seq(&mut ws).await, 1);
    assert_eq!(next_seq(&mut ws).await, 3);

    // Also skips unknown events arriving live without closing the socket.
    h.fakes
        .events
        .append(
            &StreamId::Server,
            vec![Event::Unknown {
                type_name: "from_the_future".into(),
                v: 2,
                data: serde_json::json!({"type": "from_the_future"}),
            }],
        )
        .await
        .unwrap();
    log(&h, 1).await;
    assert_eq!(next_seq(&mut ws).await, 5);
}
