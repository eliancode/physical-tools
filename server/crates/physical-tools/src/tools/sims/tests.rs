//! The simulation tools against a fake catalog and a fake installed environment (shell scripts and a receipt, see
//! `install_fake_env`). Nothing here touches the network: the install tests only reach the refusals.

use crate::ToolError;
use crate::testkit::*;
use physical_sims::{Phase, Progress, SimError};
use physical_types::permissions::PermissionMode;
use serde_json::{Value, json};

async fn call(f: &Fixture, name: &str, input: Value) -> Result<Value, ToolError> {
    f.registry()
        .invoke(
            &f.ctx(PermissionMode::Design),
            name,
            with_purpose(name, input),
        )
        .await
}

/// Every run says why it exists; the tests that are not about that add a purpose here.
fn with_purpose(name: &str, mut input: Value) -> Value {
    if name == "run_simulation"
        && let Some(o) = input.as_object_mut()
    {
        for (k, v) in [
            ("question", "Does it run?"),
            ("decision", "If not, fix the input."),
            ("assumptions", "A test run."),
        ] {
            o.entry(k).or_insert(json!(v));
        }
    }
    input
}

#[tokio::test]
async fn a_run_must_say_why() {
    let f = Fixture::new();
    let input = json!({"simulator": "fake", "program": "work", "cwd": ws(&f), "question": "Q?",
                       "decision": "D.", "assumptions": ""});
    let err = f
        .registry()
        .invoke(&f.ctx(PermissionMode::Design), "run_simulation", input)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ToolError::InvalidInput(m) if m.contains("`assumptions` is empty")),
        "{err:?}"
    );
    let missing = json!({"simulator": "fake", "program": "work", "cwd": ws(&f)});
    let err = f
        .registry()
        .invoke(&f.ctx(PermissionMode::Design), "run_simulation", missing)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ToolError::InvalidInput(m) if m.contains("question")),
        "{err:?}"
    );
    assert!(f.sims.runs.list(10).unwrap().is_empty());
    let ok = call(
        &f,
        "run_simulation",
        json!({"simulator": "fake", "program": "work", "cwd": ws(&f), "wait_s": 30}),
    )
    .await
    .unwrap();
    assert_eq!(ok["purpose"]["decision"], "If not, fix the input.");
}

fn ws(f: &Fixture) -> String {
    f.workspace.display().to_string()
}

fn sleepy_run(f: &Fixture, wait_s: u64) -> Value {
    json!({"simulator": "fake", "program": "sleepy", "cwd": ws(f), "wait_s": wait_s})
}

#[tokio::test]
async fn list_shows_each_simulator_with_its_status_and_the_store() {
    let f = Fixture::new();
    let out = call(&f, "list_simulators", json!({})).await.unwrap();
    let rows = out["simulators"].as_array().unwrap();
    let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["fake", "ghost"]);
    let fake = &rows[0];
    assert_eq!(fake["status"], "installed");
    assert_eq!(fake["size_is_approx"], false);
    assert_eq!(fake["domains"], json!(["fea"]));
    assert_eq!(rows[1]["status"], "not_installed");
    assert_eq!(rows[1]["size_is_approx"], true);
    assert!(out["table"].as_str().unwrap().contains("ghost"));
    assert!(out["store"]["envs_bytes"].is_number());

    let installed = call(&f, "list_simulators", json!({"installed_only": true}))
        .await
        .unwrap();
    assert_eq!(installed["count"], 1);
    let none = call(&f, "list_simulators", json!({"domain": "cfd"}))
        .await
        .unwrap();
    assert_eq!(none["count"], 0);
    assert!(none["note"].as_str().unwrap().contains("No simulator"));
}

#[tokio::test]
async fn info_describes_one_simulator_and_lists_the_ids_for_an_unknown_one() {
    let f = Fixture::new();
    let out = call(&f, "simulator_info", json!({"simulator": "fake"}))
        .await
        .unwrap();
    assert_eq!(
        out["catalog"]["programs"],
        json!(["work", "sleepy", "fail", "envprint"])
    );
    assert_eq!(out["status"]["status"], "installed");
    assert_eq!(out["receipt"]["catalog_version"], "1.0");
    assert_eq!(out["receipt"]["packages"], 0);
    assert_eq!(
        out["usage_notes"],
        "Test only: run `work` in the folder you pass."
    );
    assert!(out["last_install"].is_null());

    let ghost = call(&f, "simulator_info", json!({"simulator": "ghost"}))
        .await
        .unwrap();
    assert_eq!(ghost["status"]["status"], "not_installed");
    assert!(ghost["receipt"].is_null());

    let err = call(&f, "simulator_info", json!({"simulator": "nope"}))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ToolError::InvalidInput(m) if m.contains("fake") && m.contains("ghost")),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_run_of_a_simulator_that_is_not_installed_is_refused_and_creates_nothing() {
    let f = Fixture::new();
    let err = call(
        &f,
        "run_simulation",
        json!({"simulator": "ghost", "program": "work", "cwd": ws(&f), "wait_s": 0}),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err, ToolError::InvalidInput(m) if m.contains("not installed") && m.contains("install_simulator")),
        "{err:?}"
    );
    let envs: Vec<String> = std::fs::read_dir(f.sims.store.root().join("envs"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(envs, ["fake"]);
    assert!(f.sims.runs.list(10).unwrap().is_empty());
}

#[tokio::test]
async fn a_run_outside_the_project_folders_or_not_on_a_folder_is_refused() {
    let f = Fixture::new();
    let run =
        |cwd: String| json!({"simulator": "fake", "program": "work", "cwd": cwd, "wait_s": 0});
    let outside = f.dir.path().display().to_string();
    let err = call(&f, "run_simulation", run(outside)).await.unwrap_err();
    assert!(
        matches!(&err, ToolError::InvalidInput(m) if m.contains("outside")),
        "{err:?}"
    );
    let file = f.workspace.join("part.stl").display().to_string();
    let err = call(&f, "run_simulation", run(file)).await.unwrap_err();
    assert!(
        matches!(&err, ToolError::InvalidInput(m) if m.contains("not a folder")),
        "{err:?}"
    );
    let missing = f.workspace.join("nope").display().to_string();
    let err = call(&f, "run_simulation", run(missing)).await.unwrap_err();
    assert!(
        matches!(&err, ToolError::InvalidInput(m) if m.contains("There is no folder")),
        "{err:?}"
    );
    let err = call(&f, "run_simulation", run("study".into()))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ToolError::InvalidInput(m) if m.contains("relative")),
        "{err:?}"
    );
    assert!(f.sims.runs.list(10).unwrap().is_empty());
}

#[tokio::test]
async fn a_run_returns_its_result_and_the_files_it_changed() {
    let f = Fixture::new();
    let out = call(
        &f,
        "run_simulation",
        json!({"simulator": "fake", "program": "work", "args": ["-v"], "cwd": ws(&f), "wait_s": 30}),
    )
    .await
    .unwrap();
    assert_eq!(out["state"], "succeeded");
    assert_eq!(out["exit_code"], 0);
    assert!(
        out["stdout_tail"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l == "out line"),
        "{out}"
    );
    let changed: Vec<&str> = out["files_changed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["path"].as_str().unwrap())
        .collect();
    assert!(
        changed.iter().any(|p| p.ends_with("created.txt")),
        "{changed:?}"
    );
    assert!(f.workspace.join("created.txt").exists());
    assert!(out.get("note").is_none());
}

#[tokio::test]
async fn an_unknown_program_is_refused_with_the_allowed_ones() {
    let f = Fixture::new();
    let err = call(
        &f,
        "run_simulation",
        json!({"simulator": "fake", "program": "rm", "cwd": ws(&f), "wait_s": 0}),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err, ToolError::InvalidInput(m) if m.contains("work") && m.contains("sleepy")),
        "{err:?}"
    );
}

#[tokio::test]
async fn status_lists_recent_runs_without_a_run_id_and_reads_one_by_id() {
    let f = Fixture::new();
    let run = call(
        &f,
        "run_simulation",
        json!({"simulator": "fake", "program": "work", "cwd": ws(&f), "wait_s": 30}),
    )
    .await
    .unwrap();
    let id = run["id"].as_str().unwrap();

    let listed = call(&f, "simulation_status", json!({})).await.unwrap();
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["runs"][0]["id"], id);
    assert_eq!(listed["runs"][0]["state"], "succeeded");
    assert_eq!(listed["runs"][0]["simulator"], "fake");

    let one = call(&f, "simulation_status", json!({"run_id": id}))
        .await
        .unwrap();
    assert_eq!(one["state"], "succeeded");

    let err = call(&f, "simulation_status", json!({"run_id": "run_missing"}))
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::InvalidInput(_)), "{err:?}");
    let err = call(&f, "simulation_status", json!({"wait_s": 5}))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ToolError::InvalidInput(m) if m.contains("run_id")),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_long_run_is_still_running_until_it_is_cancelled() {
    let f = Fixture::new();
    let started = call(&f, "run_simulation", sleepy_run(&f, 0)).await.unwrap();
    assert_eq!(started["state"], "running");
    let id = started["id"].as_str().unwrap().to_string();
    assert!(
        started["note"]
            .as_str()
            .unwrap()
            .contains("do not start it again"),
        "{started}"
    );

    let still = call(&f, "simulation_status", json!({"run_id": id}))
        .await
        .unwrap();
    assert_eq!(still["state"], "running");

    let cancelled = call(&f, "cancel_simulation", json!({"run_id": id}))
        .await
        .unwrap();
    assert_eq!(cancelled["state"], "cancelled");

    let err = call(&f, "cancel_simulation", json!({"run_id": id}))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ToolError::InvalidInput(m) if m.contains("already ended")),
        "{err:?}"
    );
}

#[tokio::test]
async fn uninstall_is_refused_while_a_run_uses_the_simulator() {
    let f = Fixture::new();
    let started = call(&f, "run_simulation", sleepy_run(&f, 0)).await.unwrap();
    let id = started["id"].as_str().unwrap().to_string();

    let err = call(&f, "uninstall_simulator", json!({"simulator": "fake"}))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ToolError::InvalidInput(m) if m.contains("in use")),
        "{err:?}"
    );
    assert!(f.sims.store.env_dir("fake").exists());

    call(&f, "cancel_simulation", json!({"run_id": id}))
        .await
        .unwrap();
    let out = call(&f, "uninstall_simulator", json!({"simulator": "fake"}))
        .await
        .unwrap();
    assert_eq!(out["status"], "not_installed");
    assert!(!f.sims.store.env_dir("fake").exists());
    let info = call(&f, "simulator_info", json!({"simulator": "fake"}))
        .await
        .unwrap();
    assert_eq!(info["status"]["status"], "not_installed");
}

#[tokio::test]
async fn clean_cache_reports_the_bytes_it_freed() {
    let f = Fixture::new();
    let out = call(&f, "clean_simulator_cache", json!({})).await.unwrap();
    assert!(out["freed_bytes"].is_u64(), "{out}");
    assert!(out["note"].as_str().unwrap().contains("stay"));
}

#[tokio::test]
async fn install_refuses_an_installed_simulator() {
    let f = Fixture::new();
    let err = call(
        &f,
        "install_simulator",
        json!({"simulator": "fake", "wait_s": 30}),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err, ToolError::InvalidInput(m) if m.contains("already installed") && m.contains("force")),
        "{err:?}"
    );
    // The refusal left the installed environment alone.
    assert!(f.sims.store.env_dir("fake").join("bin/work").exists());
}

#[tokio::test]
async fn install_attaches_to_an_install_already_in_flight_and_starts_no_other() {
    let f = Fixture::new();
    // Stands in for an install this server started: it is running and has published one progress snapshot.
    let job = f.sims.installs.fake_in_flight("ghost");
    job.send_modify(|s| {
        s.progress = Some(Progress {
            phase: Phase::Downloading,
            packages_total: 4,
            packages_done: 1,
            bytes_total: 100,
            bytes_done: 25,
            started_at: "2026-12-08T10:00:00+00:00".into(),
            updated_at: "2026-12-08T10:00:05+00:00".into(),
            pid: 1,
        })
    });
    let out = call(
        &f,
        "install_simulator",
        json!({"simulator": "ghost", "wait_s": 0}),
    )
    .await
    .unwrap();
    assert_eq!(out["status"], "installing");
    assert_eq!(out["progress"]["packages_done"], 1);
    assert_eq!(out["progress"]["phase"], "downloading");
    assert!(
        out["note"]
            .as_str()
            .unwrap()
            .contains("do not call install_simulator again"),
        "{out}"
    );
    assert!(!f.sims.store.env_dir("ghost").exists());
    // Keeps the sender alive until here, so the job stays in flight.
    drop(job);
}

#[test]
fn sim_errors_map_to_invalid_input_for_mistakes_and_failed_for_machine_faults() {
    use crate::tools::sims::sim_error;
    let not_installed = SimError::NotInstalled {
        id: "x".into(),
        install_hint: "Install it with `install_simulator`.".into(),
    };
    assert!(
        matches!(sim_error(&not_installed), ToolError::InvalidInput(m) if m.contains("install_simulator"))
    );
    assert!(matches!(
        sim_error(&SimError::Busy {
            id: "x".into(),
            what: "in use".into()
        }),
        ToolError::InvalidInput(_)
    ));
    assert!(matches!(
        sim_error(&SimError::Download("network down".into())),
        ToolError::Failed(m) if m.contains("network down")
    ));
}

#[tokio::test]
async fn ask_mode_refuses_install_and_run() {
    let f = Fixture::new();
    let r = f.registry();
    for (name, input) in [
        ("install_simulator", json!({"simulator": "ghost"})),
        (
            "run_simulation",
            json!({"simulator": "fake", "program": "work", "cwd": ws(&f)}),
        ),
    ] {
        let err = r
            .invoke(&f.ctx(PermissionMode::Ask), name, with_purpose(name, input))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ToolError::Denied(m) if m.contains("`simulate`")),
            "{name}: {err:?}"
        );
    }
    assert!(!f.sims.store.env_dir("ghost").exists());
    assert!(f.sims.runs.list(10).unwrap().is_empty());
}

#[tokio::test]
async fn unknown_fields_and_out_of_range_numbers_are_refused() {
    let f = Fixture::new();
    let err = call(
        &f,
        "run_simulation",
        json!({"simulator": "fake", "program": "work", "cwd": ws(&f), "shell": "sh"}),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ToolError::InvalidInput(_)), "{err:?}");
    let err = call(
        &f,
        "run_simulation",
        json!({"simulator": "fake", "program": "work", "cwd": ws(&f), "timeout_s": 0}),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err, ToolError::InvalidInput(m) if m.contains("between 1 and")),
        "{err:?}"
    );
    let err = call(
        &f,
        "simulation_status",
        json!({"run_id": "run_x", "wait_s": 301}),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ToolError::InvalidInput(_)), "{err:?}");
}
