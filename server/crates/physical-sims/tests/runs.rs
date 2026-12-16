//! Runs against a fake simulator: shell scripts in `envs/fake/bin/` and a receipt, so no network is needed. Each test
//! uses its own temporary store and working folder.

use physical_sims::{
    Catalog, DEFAULT_TIMEOUT, FileKind, MAX_ASSUMPTIONS_CHARS, MAX_TIMEOUT, Purpose, Receipt,
    RunManager, RunRecord, RunRequest, RunState, SimError, Status, Store, install, running_runs,
    uninstall,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const WORK_SCRIPT: &str = "#!/bin/sh\necho 'out line'\necho 'err line' >&2\necho hi > created.txt\necho more >> input.txt\n";
const SLEEPY_SCRIPT: &str = "#!/bin/sh\nsleep 30\n";
const FAIL_SCRIPT: &str = "#!/bin/sh\necho boom >&2\nexit 3\n";
const ENV_SCRIPT: &str = "#!/bin/sh\nenv\n";

/// A catalog entry for `id`. `fake` is installed in the fixture; `ghost` is not.
fn entry_toml(id: &str) -> String {
    format!(
        r#"
id = "{id}"
name = "Fake {id}"
version = "1.0"
summary = "A stand-in simulator for tests."
domains = ["fea"]
homepage = "https://example.invalid"
license = "MIT"
gpu = "none"
approx_size_mb = 1
platforms = ["linux-64"]
channels = ["conda-forge"]
specs = ["{id} ==1.0"]
programs = ["work", "sleepy", "fail", "envprint"]

[results]
formats = ["vtu"]
how = "Test only."

[check]
program = "work"
args = ["-v"]
expect = "1.0"

[usage]
notes = "Test only."
"#
    )
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: Store,
    catalog: Catalog,
    work: PathBuf,
}

fn write_script(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A store with `fake` installed (scripts and receipt) and a working folder holding `input.txt`.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("sims"));
    store.ensure_dirs().unwrap();

    let bin = store.env_dir("fake").join("bin");
    fs::create_dir_all(&bin).unwrap();
    write_script(&bin.join("work"), WORK_SCRIPT);
    write_script(&bin.join("sleepy"), SLEEPY_SCRIPT);
    write_script(&bin.join("fail"), FAIL_SCRIPT);
    write_script(&bin.join("envprint"), ENV_SCRIPT);
    fs::write(bin.join("not-executable"), "data").unwrap();
    Receipt {
        id: "fake".into(),
        catalog_version: "1.0".into(),
        specs: vec!["fake ==1.0".into()],
        packages: vec![],
        installed_at: "2026-12-08T10:00:00+00:00".into(),
        check_output: "fake 1.0".into(),
        size_bytes: 0,
        exclusive_bytes: 0,
    }
    .write_atomic(&store.receipt_path("fake"))
    .unwrap();

    let work = dir.path().join("work");
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join("input.txt"), "before\n").unwrap();

    let fake = entry_toml("fake");
    let ghost = entry_toml("ghost");
    let catalog = Catalog::from_sources(&[("fake.toml", &fake), ("ghost.toml", &ghost)]).unwrap();
    Fixture {
        _dir: dir,
        store,
        catalog,
        work,
    }
}

fn manager(f: &Fixture, max_parallel: usize) -> RunManager {
    RunManager::new(f.store.clone(), f.catalog.clone(), max_parallel)
}

fn request(program: &str, cwd: &Path, timeout: Duration) -> RunRequest {
    RunRequest {
        simulator: "fake".into(),
        program: program.into(),
        args: vec![],
        cwd: cwd.to_path_buf(),
        timeout,
        purpose: purpose(),
    }
}

fn purpose() -> Purpose {
    Purpose {
        question: "Does it work?".into(),
        decision: "If not, fix it.".into(),
        assumptions: "A test.".into(),
    }
}

#[tokio::test]
async fn a_run_without_its_purpose_is_refused_and_nothing_starts() {
    let f = fixture();
    let m = manager(&f, 2);
    for blank in ["question", "decision", "assumptions"] {
        let mut req = request("work", &f.work, Duration::from_secs(10));
        match blank {
            "question" => req.purpose.question = "  ".into(),
            "decision" => req.purpose.decision = String::new(),
            _ => req.purpose.assumptions = "x".repeat(MAX_ASSUMPTIONS_CHARS + 1),
        }
        let err = m.start(req).await.unwrap_err();
        assert!(
            matches!(&err, SimError::InvalidRequest(m) if m.contains(&format!("`{blank}`"))),
            "{blank}: {err}"
        );
    }
    assert!(m.list(10).unwrap().is_empty());
    let ok = m
        .start(request("work", &f.work, Duration::from_secs(10)))
        .await
        .unwrap();
    assert_eq!(ok.purpose.unwrap().question, "Does it work?");
}

#[tokio::test]
async fn succeeded_run_reports_its_output_and_changed_files() {
    let f = fixture();
    let m = manager(&f, 2);
    let started = m
        .start(request("work", &f.work, DEFAULT_TIMEOUT))
        .await
        .unwrap();
    assert_eq!(started.state, RunState::Running);
    assert!(started.pid.is_some());
    assert!(started.pid_start_time.is_some());
    assert_eq!(started.simulator_version, "1.0");
    assert!(started.warning.is_none());

    let view = m.wait(&started.id, Duration::from_secs(20)).await.unwrap();
    assert_eq!(view.record.state, RunState::Succeeded);
    assert_eq!(view.record.exit_code, Some(0));
    assert!(view.record.duration_s.is_some());
    assert_eq!(view.stdout_tail, vec!["out line".to_string()]);
    assert_eq!(view.stderr_tail, vec!["err line".to_string()]);
    assert!(view.log_paths.stdout.ends_with("stdout.log"));

    let changed: Vec<(PathBuf, FileKind)> = view
        .record
        .files_changed
        .iter()
        .map(|c| (c.path.clone(), c.kind))
        .collect();
    assert_eq!(
        changed,
        vec![
            (PathBuf::from("created.txt"), FileKind::Created),
            (PathBuf::from("input.txt"), FileKind::Modified),
        ]
    );
    assert!(!view.record.files_changed_truncated);

    // The record on disk says the same thing.
    let again = m.get(&started.id).unwrap();
    assert_eq!(again.record.state, RunState::Succeeded);
    assert_eq!(again.record.files_changed, view.record.files_changed);
}

#[tokio::test]
async fn run_sees_the_base_environment_and_none_of_the_hosts_variables() {
    let f = fixture();
    // SAFETY: only this test sets this variable, and it is removed again before the test ends.
    unsafe { std::env::set_var("PHYSICAL_TEST_SECRET", "x") };
    let m = manager(&f, 2);
    let started = m.start(request("envprint", &f.work, DEFAULT_TIMEOUT)).await;
    unsafe { std::env::remove_var("PHYSICAL_TEST_SECRET") };
    let started = started.unwrap();
    let view = m.wait(&started.id, Duration::from_secs(20)).await.unwrap();
    assert_eq!(
        view.record.state,
        RunState::Succeeded,
        "{:?}",
        view.stderr_tail
    );
    let printed = view.stdout_tail.join("\n");
    assert!(!printed.contains("PHYSICAL_TEST_SECRET"), "{printed}");
    assert!(
        printed.contains("CONDA_PREFIX="),
        "the activation ran: {printed}"
    );
    assert!(
        printed.contains("PATH=") && printed.contains(f.store.env_dir("fake").to_str().unwrap()),
        "{printed}"
    );
}

#[tokio::test]
async fn failed_run_has_its_exit_code_and_error_output() {
    let f = fixture();
    let m = manager(&f, 2);
    let started = m
        .start(request("fail", &f.work, DEFAULT_TIMEOUT))
        .await
        .unwrap();
    let view = m.wait(&started.id, Duration::from_secs(20)).await.unwrap();
    assert_eq!(view.record.state, RunState::Failed);
    assert_eq!(view.record.exit_code, Some(3));
    assert_eq!(view.stderr_tail, vec!["boom".to_string()]);
}

#[tokio::test]
async fn uninstalled_simulator_is_refused_and_nothing_is_created() {
    let f = fixture();
    let m = manager(&f, 2);
    let mut req = request("work", &f.work, DEFAULT_TIMEOUT);
    req.simulator = "ghost".into();
    match m.start(req).await {
        Err(SimError::NotInstalled { id, install_hint }) => {
            assert_eq!(id, "ghost");
            assert!(install_hint.contains("install_simulator"), "{install_hint}");
        }
        other => panic!("expected NotInstalled, got {other:?}"),
    }
    assert!(!f.store.env_dir("ghost").exists());
    assert!(!f.store.root().join("envs").join("ghost").exists());
    assert!(running_runs(&f.store).unwrap().is_empty());
}

#[tokio::test]
async fn unknown_simulator_lists_the_known_ids() {
    let f = fixture();
    let m = manager(&f, 2);
    let mut req = request("work", &f.work, DEFAULT_TIMEOUT);
    req.simulator = "nastran".into();
    assert!(matches!(
        m.start(req).await,
        Err(SimError::UnknownSimulator { .. })
    ));
}

#[tokio::test]
async fn programs_outside_the_allowed_list_are_refused() {
    let f = fixture();
    let m = manager(&f, 2);

    // Present in bin/ but not in the catalog entry's programs.
    match m
        .start(request("not-executable", &f.work, DEFAULT_TIMEOUT))
        .await
    {
        Err(SimError::ProgramNotAllowed { allowed, .. }) => {
            assert!(allowed.contains(&"work".to_string()));
        }
        other => panic!("expected ProgramNotAllowed, got {other:?}"),
    }
    match m.start(request("rm", &f.work, DEFAULT_TIMEOUT)).await {
        Err(SimError::ProgramNotAllowed { .. }) => {}
        other => panic!("expected ProgramNotAllowed, got {other:?}"),
    }
    for bad in ["/bin/sh", "bin/work", "", ".", ".."] {
        match m.start(request(bad, &f.work, DEFAULT_TIMEOUT)).await {
            Err(SimError::InvalidRequest(_)) => {}
            other => panic!("expected InvalidRequest for {bad:?}, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn bad_folders_and_timeouts_are_refused() {
    let f = fixture();
    let m = manager(&f, 2);
    let missing = f.work.join("missing");
    assert!(matches!(
        m.start(request("work", &missing, DEFAULT_TIMEOUT)).await,
        Err(SimError::InvalidRequest(_))
    ));
    assert!(matches!(
        m.start(request("work", Path::new("relative"), DEFAULT_TIMEOUT))
            .await,
        Err(SimError::InvalidRequest(_))
    ));
    assert!(matches!(
        m.start(request("work", &f.work, Duration::ZERO)).await,
        Err(SimError::InvalidRequest(_))
    ));
    assert!(matches!(
        m.start(request(
            "work",
            &f.work,
            MAX_TIMEOUT + Duration::from_secs(1)
        ))
        .await,
        Err(SimError::InvalidRequest(_))
    ));
    assert!(running_runs(&f.store).unwrap().is_empty());
}

#[tokio::test]
async fn run_past_its_time_limit_is_stopped_as_timed_out() {
    let f = fixture();
    let m = manager(&f, 2);
    let started = m
        .start(request("sleepy", &f.work, Duration::from_secs(1)))
        .await
        .unwrap();
    let began = Instant::now();
    let view = m.wait(&started.id, Duration::from_secs(20)).await.unwrap();
    assert_eq!(view.record.state, RunState::TimedOut);
    assert!(began.elapsed() < Duration::from_secs(10));
    // The process group is gone: the leader's pid no longer answers signals.
    let pid = started.pid.unwrap() as i32;
    assert_ne!(unsafe { libc::kill(pid, 0) }, 0);
}

#[tokio::test]
async fn cancelled_run_is_stopped_and_cannot_be_cancelled_twice() {
    let f = fixture();
    let m = manager(&f, 2);
    let started = m
        .start(request("sleepy", &f.work, DEFAULT_TIMEOUT))
        .await
        .unwrap();
    let view = m.cancel(&started.id).await.unwrap();
    assert_eq!(view.record.state, RunState::Cancelled);
    assert_eq!(
        m.get(&started.id).unwrap().record.state,
        RunState::Cancelled
    );
    match m.cancel(&started.id).await {
        Err(SimError::RunNotRunning { state, .. }) => assert_eq!(state, "cancelled"),
        other => panic!("expected RunNotRunning, got {other:?}"),
    }
}

#[tokio::test]
async fn parallel_limit_refuses_a_second_run_and_names_the_first() {
    let f = fixture();
    let m = manager(&f, 1);
    let first = m
        .start(request("sleepy", &f.work, DEFAULT_TIMEOUT))
        .await
        .unwrap();
    match m.start(request("work", &f.work, DEFAULT_TIMEOUT)).await {
        Err(SimError::TooManyRuns { max, running }) => {
            assert_eq!(max, 1);
            assert_eq!(running, vec![first.id.clone()]);
        }
        other => panic!("expected TooManyRuns, got {other:?}"),
    }
    m.cancel(&first.id).await.unwrap();
    assert!(running_runs(&f.store).unwrap().is_empty());
}

#[tokio::test]
async fn run_whose_process_is_gone_is_marked_lost() {
    let f = fixture();
    let m = manager(&f, 2);

    // A pid that has exited and been reaped.
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let dead_pid = child.id();
    child.wait().unwrap();

    write_run(&f, "run_lostdead0001", Some(dead_pid), Some(1));
    // Our own pid, but with a start time that is not ours: a reused pid.
    write_run(&f, "run_lostreuse0002", Some(std::process::id()), Some(1));

    for id in ["run_lostdead0001", "run_lostreuse0002"] {
        assert_eq!(m.get(id).unwrap().record.state, RunState::Lost, "{id}");
    }
    let listed = m.list(10).unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|r| r.state == RunState::Lost));
    assert!(running_runs(&f.store).unwrap().is_empty());
}

#[tokio::test]
async fn uninstall_is_refused_while_a_run_holds_the_lock() {
    let f = fixture();
    let m = manager(&f, 2);
    let entry = f.catalog.get("fake").unwrap().clone();
    let started = m
        .start(request("sleepy", &f.work, DEFAULT_TIMEOUT))
        .await
        .unwrap();

    match uninstall(&f.store, &entry) {
        Err(SimError::Busy { id, .. }) => assert_eq!(id, "fake"),
        other => panic!("expected Busy, got {other:?}"),
    }
    assert!(matches!(
        install::status(&f.store, &entry).status,
        Status::Installed { .. }
    ));

    m.cancel(&started.id).await.unwrap();
    uninstall(&f.store, &entry).expect("uninstall once the run has ended");
    assert_eq!(
        install::status(&f.store, &entry).status,
        Status::NotInstalled
    );
}

#[tokio::test]
async fn wait_returns_as_soon_as_the_run_ends() {
    let f = fixture();
    let m = manager(&f, 2);
    let started = m
        .start(request("work", &f.work, DEFAULT_TIMEOUT))
        .await
        .unwrap();
    let began = Instant::now();
    let view = m.wait(&started.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(view.record.state, RunState::Succeeded);
    assert!(began.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn wait_returns_the_running_view_when_its_time_runs_out() {
    let f = fixture();
    let m = manager(&f, 2);
    let started = m
        .start(request("sleepy", &f.work, DEFAULT_TIMEOUT))
        .await
        .unwrap();
    let view = m
        .wait(&started.id, Duration::from_millis(300))
        .await
        .unwrap();
    assert_eq!(view.record.state, RunState::Running);
    m.cancel(&started.id).await.unwrap();
}

#[tokio::test]
async fn malformed_and_missing_run_ids_are_refused() {
    let f = fixture();
    let m = manager(&f, 2);
    assert!(matches!(m.get("../etc"), Err(SimError::InvalidRequest(_))));
    assert!(matches!(
        m.get("run_Upper"),
        Err(SimError::InvalidRequest(_))
    ));
    assert!(matches!(
        m.get("run_nothere0001"),
        Err(SimError::RunNotFound { .. })
    ));
}

/// Writes a `running` record for `id` straight to the store, as a server that died mid-run would have left it.
fn write_run(f: &Fixture, id: &str, pid: Option<u32>, pid_start_time: Option<u64>) {
    let dir = f.store.runs_dir().join(id);
    fs::create_dir_all(&dir).unwrap();
    let record = RunRecord {
        id: id.into(),
        simulator: "fake".into(),
        simulator_version: "1.0".into(),
        program: "work".into(),
        args: vec![],
        purpose: None,
        cwd: f.work.clone(),
        state: RunState::Running,
        pid,
        pid_start_time,
        started_at: "2026-12-08T10:00:00.000Z".into(),
        ended_at: None,
        duration_s: None,
        exit_code: None,
        signal: None,
        timeout_s: 600.0,
        warning: None,
        files_changed: vec![],
        files_changed_truncated: false,
    };
    fs::write(dir.join("run.json"), serde_json::to_vec(&record).unwrap()).unwrap();
}
