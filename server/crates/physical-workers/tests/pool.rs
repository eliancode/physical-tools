//! The worker pool against the sample Python worker (`workers/echo_worker.py`). Skipped, with a note, where python3 is
//! not installed.

use physical_workers::{PoolConfig, WorkerCaller, WorkerError, WorkerPool, WorkerSpec};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn python() -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join("python3"))
        .find(|p| p.is_file())
}

fn echo_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../workers/echo_worker.py")
}

/// The echo worker's spec, or None (the test is skipped) without python3.
fn echo_spec() -> Option<WorkerSpec> {
    let Some(py) = python() else {
        eprintln!("skipped: python3 is not installed");
        return None;
    };
    Some(WorkerSpec {
        name: "echo".into(),
        command: vec![
            py.display().to_string(),
            echo_script().display().to_string(),
        ],
        cwd: None,
    })
}

fn fast_restarts() -> PoolConfig {
    PoolConfig {
        backoff_base: Duration::from_millis(10),
        backoff_max: Duration::from_millis(50),
    }
}

fn pid_alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

#[tokio::test]
async fn a_call_gets_its_reply() {
    let Some(spec) = echo_spec() else { return };
    let pool = WorkerPool::new([spec]);
    let v = pool
        .call(
            "echo",
            "echo",
            json!({"hello": "world"}),
            Duration::from_secs(20),
        )
        .await
        .unwrap();
    assert_eq!(v, json!({"hello": "world"}));
}

#[tokio::test]
async fn concurrent_calls_are_matched_to_their_own_replies() {
    let Some(spec) = echo_spec() else { return };
    let pool = std::sync::Arc::new(WorkerPool::new([spec]));
    let calls = (0..32).map(|i| {
        let pool = pool.clone();
        tokio::spawn(async move {
            let v = pool
                .call("echo", "echo", json!({"n": i}), Duration::from_secs(20))
                .await
                .unwrap();
            (i, v)
        })
    });
    for c in futures::future::join_all(calls).await {
        let (i, v) = c.unwrap();
        assert_eq!(v, json!({"n": i}));
    }
}

#[tokio::test]
async fn a_reported_error_is_returned_and_the_worker_lives_on() {
    let Some(spec) = echo_spec() else { return };
    let pool = WorkerPool::new([spec]);
    let err = pool
        .call(
            "echo",
            "fail",
            json!({"message": "no"}),
            Duration::from_secs(20),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, WorkerError::Reported(ref s) if s == "no"),
        "{err:?}"
    );
    let pid_before = pool.pid("echo").await;
    pool.call("echo", "echo", json!(1), Duration::from_secs(20))
        .await
        .unwrap();
    assert_eq!(
        pool.pid("echo").await,
        pid_before,
        "a reported error must not restart the worker"
    );
}

#[tokio::test]
async fn a_call_that_outlives_its_timeout_kills_the_worker() {
    let Some(spec) = echo_spec() else { return };
    let pool = WorkerPool::new([spec]);
    pool.call("echo", "echo", json!(0), Duration::from_secs(20))
        .await
        .unwrap();
    let pid = pool.pid("echo").await.expect("a running worker");
    let started = Instant::now();
    let err = pool
        .call(
            "echo",
            "sleep",
            json!({"seconds": 30}),
            Duration::from_millis(300),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, WorkerError::Timeout(_)), "{err:?}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the timeout must not wait for the sleep"
    );
    // The worker is gone (reaped, or dead within a moment) and the next call starts a fresh one.
    for _ in 0..50 {
        if !pid_alive(pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!pid_alive(pid), "the timed-out worker must be killed");
    let v = pool
        .call("echo", "echo", json!("after"), Duration::from_secs(20))
        .await
        .unwrap();
    assert_eq!(v, json!("after"));
    assert_ne!(pool.pid("echo").await, Some(pid));
}

#[tokio::test]
async fn a_crashed_worker_is_restarted_on_the_next_call() {
    let Some(spec) = echo_spec() else { return };
    let pool = WorkerPool::with_config([spec], fast_restarts());
    let first = pool
        .call("echo", "echo", json!(1), Duration::from_secs(20))
        .await
        .unwrap();
    assert_eq!(first, json!(1));
    let err = pool
        .call("echo", "crash", json!({}), Duration::from_secs(20))
        .await
        .unwrap_err();
    match &err {
        WorkerError::Crashed(why) => assert!(why.contains("exited"), "{why}"),
        other => panic!("expected a crash, got {other:?}"),
    }
    let v = pool
        .call("echo", "echo", json!(2), Duration::from_secs(20))
        .await
        .unwrap();
    assert_eq!(v, json!(2));
}

#[tokio::test]
async fn the_crash_message_carries_the_last_stderr() {
    let Some(spec) = echo_spec() else { return };
    let pool = WorkerPool::with_config([spec], fast_restarts());
    pool.call("echo", "stderr", json!({}), Duration::from_secs(20))
        .await
        .unwrap();
    let err = pool
        .call("echo", "crash", json!({}), Duration::from_secs(20))
        .await
        .unwrap_err();
    let WorkerError::Crashed(why) = err else {
        panic!("expected a crash")
    };
    assert!(why.contains("a line on stderr"), "{why}");
}

#[tokio::test]
async fn a_missing_binary_is_unavailable_with_the_reason() {
    let pool = WorkerPool::new([WorkerSpec {
        name: "ghost".into(),
        command: vec!["/nonexistent/physical-worker-binary".into()],
        cwd: None,
    }]);
    let err = pool
        .call("ghost", "echo", json!(1), Duration::from_secs(5))
        .await
        .unwrap_err();
    match err {
        WorkerError::Unavailable(name, why) => {
            assert_eq!(name, "ghost");
            assert!(why.contains("not found"), "{why}");
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
}

#[tokio::test]
async fn an_unknown_worker_name_is_unavailable() {
    let pool = WorkerPool::new([]);
    let err = pool
        .call("nobody", "echo", json!(1), Duration::from_secs(5))
        .await
        .unwrap_err();
    assert!(
        matches!(err, WorkerError::Unavailable(ref n, _) if n == "nobody"),
        "{err:?}"
    );
}

#[tokio::test]
async fn dropping_the_pool_kills_its_workers() {
    let Some(spec) = echo_spec() else { return };
    let pool = WorkerPool::new([spec]);
    pool.call("echo", "echo", json!(0), Duration::from_secs(20))
        .await
        .unwrap();
    let pid = pool.pid("echo").await.expect("a running worker");
    drop(pool);
    for _ in 0..50 {
        if !pid_alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the worker outlived its pool");
}
