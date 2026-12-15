//! `show_simulation` against a run of the fake simulator and small result files written into the workspace.

use crate::ToolError;
use crate::testkit::*;
use physical_types::permissions::PermissionMode;
use serde_json::{Value, json};

const TET: &str = "# vtk DataFile Version 3.0
tet
ASCII
DATASET UNSTRUCTURED_GRID
POINTS 4 float
0 0 0
10 0 0
0 10 0
0 0 10
CELLS 1 5
4 0 1 2 3
CELL_TYPES 1
10
POINT_DATA 4
SCALARS T float 1
LOOKUP_TABLE default
20 30 40 50
VECTORS DISP float
0 0 0
0 0 -0.1
0 0 0
0 0 0
";

async fn call(f: &Fixture, name: &str, input: Value) -> Result<Value, ToolError> {
    f.registry()
        .invoke(&f.ctx(PermissionMode::Design), name, input)
        .await
}

/// A finished run of the fake simulator, with `tet.vtk` in its folder.
async fn finished_run(f: &Fixture) -> String {
    std::fs::write(f.workspace.join("tet.vtk"), TET).unwrap();
    let out = call(
        f,
        "run_simulation",
        json!({"simulator": "fake", "program": "work", "cwd": f.workspace.display().to_string(),
               "wait_s": 30, "question": "Does the bracket hold 50 N?",
               "decision": "If not, add a rib.", "assumptions": "PETG across layers, 25 MPa, safety 2."}),
    )
    .await
    .unwrap();
    assert_eq!(out["state"], "succeeded");
    out["id"].as_str().unwrap().to_string()
}

fn field_card(run: &str) -> Value {
    json!({
        "view": "field",
        "title": "Bracket, 50 N",
        "results": [{"run_id": run, "path": "tet.vtk"}],
        "fields": [{"array": "T", "label": "Temperature", "unit": "°C"}],
        "deform": {"array": "DISP"},
        "scale": {"limit": 45},
        "labels": [{"at": [0, 0, 10], "text": "hottest"}],
        "verdict": "fails",
        "reason": "50 °C at the tip, limit 45 °C.",
    })
}

#[tokio::test]
async fn a_field_card_carries_the_runs_purpose_and_pages_of_the_converted_result() {
    let f = Fixture::new();
    let run = finished_run(&f).await;
    let out = call(&f, "show_simulation", field_card(&run)).await.unwrap();
    assert_eq!(out["view"], "field");
    assert_eq!(out["summary"]["question"], "Does the bracket hold 50 N?");
    assert_eq!(out["summary"]["verdict"], "fails");
    assert_eq!(out["display"]["field"], "T");
    assert_eq!(out["display"]["scale"]["mode"], "limit");
    assert_eq!(out["display"]["step"], "last");
    // Largest displacement 0.1 on a model 17 mm across: scaled so it shows.
    let scale = out["display"]["deform"]["scale"].as_f64().unwrap();
    assert!((5.0..=20.0).contains(&scale), "{scale}");
    assert_eq!(out["results"][0]["fields"][0]["range"], json!([20.0, 50.0]));

    let variants = out["viewer"]["variants"].as_array().unwrap();
    assert_eq!(variants.len(), 1);
    assert_eq!(out["viewer"]["data_tool"], "preview_data");
    let args = variants[0]["args"].clone();
    assert_eq!(args["kind"], "simulation");
    let header = call(&f, "preview_data", args.clone()).await.unwrap();
    assert_eq!(header["kind"], "simulation");
    assert_eq!(header["objects"][0]["role"], "part");
    assert_eq!(header["fields"][0]["label"], "Temperature");
    let mut page = header["next_page"].as_u64();
    let mut whats = vec![];
    while let Some(n) = page {
        let mut a = args.clone();
        a["page"] = json!(n);
        let p = call(&f, "preview_data", a).await.unwrap();
        for c in p["chunks"].as_array().unwrap() {
            whats.push(c["what"].as_str().unwrap().to_string());
        }
        page = p["next_page"].as_u64();
    }
    for w in ["positions", "triangles", "displacement", "values"] {
        assert!(whats.iter().any(|x| x == w), "{w} in {whats:?}");
    }
}

#[tokio::test]
async fn mistakes_are_refused_with_what_to_do() {
    let f = Fixture::new();
    let run = finished_run(&f).await;
    let refused = async |input: Value| match call(&f, "show_simulation", input).await {
        Err(ToolError::InvalidInput(m)) => m,
        other => panic!("{other:?}"),
    };

    let mut v = field_card(&run);
    v["fields"][0]["array"] = json!("S");
    let m = refused(v).await;
    assert!(m.contains("no array `S`") && m.contains("T (1)"), "{m}");

    let mut v = field_card(&run);
    v["view"] = json!("compare");
    assert!(refused(v).await.contains("2 to 4"));

    let mut v = field_card(&run);
    v["results"][0]["path"] = json!("../../../../../../etc/hostname");
    assert!(refused(v).await.contains("outside"));

    let mut v = field_card(&run);
    v["reason"] = json!("x".repeat(200));
    assert!(refused(v).await.contains("at most 160"));

    let mut v = field_card(&run);
    v["labels"] = json!(
        (0..6)
            .map(|i| json!({"at": [0, 0, i], "text": "x"}))
            .collect::<Vec<_>>()
    );
    assert!(refused(v).await.contains("At most 5"));

    let mut v = field_card(&run);
    v["scale"] = json!({"mode": "fixed", "min": 3});
    assert!(refused(v).await.contains("`min` and `max`"));

    let mut v = field_card(&run);
    v["results"][0]["run_id"] = json!("run_missing");
    refused(v).await;
}

#[tokio::test]
async fn compare_converts_every_variant_and_a_running_run_is_refused() {
    let f = Fixture::new();
    let run = finished_run(&f).await;
    let mut v = field_card(&run);
    v["view"] = json!("compare");
    v["results"] = json!([
        {"run_id": run, "path": "tet.vtk", "label": "3 walls"},
        {"run_id": run, "path": f.workspace.join("tet.vtk").display().to_string(), "label": "4 walls"},
    ]);
    let out = call(&f, "show_simulation", v).await.unwrap();
    let labels: Vec<&str> = out["viewer"]["variants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels, ["3 walls", "4 walls"]);

    let running = call(
        &f,
        "run_simulation",
        json!({"simulator": "fake", "program": "sleepy", "cwd": f.workspace.display().to_string(),
               "wait_s": 0, "question": "Q?", "decision": "D.", "assumptions": "A."}),
    )
    .await
    .unwrap();
    let id = running["id"].as_str().unwrap();
    let mut v = field_card(id);
    v["results"][0]["path"] = json!("tet.vtk");
    let err = call(&f, "show_simulation", v).await.unwrap_err();
    assert!(
        matches!(&err, ToolError::InvalidInput(m) if m.contains("still running")),
        "{err:?}"
    );
    call(&f, "cancel_simulation", json!({"run_id": id}))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_plot_card_reads_csv() {
    let f = Fixture::new();
    let run = finished_run(&f).await;
    std::fs::write(
        f.workspace.join("force.csv"),
        "displacement [mm],force [N]\n0,0\n0.5,20\n1.0,35\n",
    )
    .unwrap();
    let out = call(
        &f,
        "show_simulation",
        json!({"view": "plot", "title": "Snap fit force", "results": [{"run_id": run, "path": "force.csv"}],
               "verdict": "ok", "reason": "35 N at full travel, below 40 N."}),
    )
    .await
    .unwrap();
    assert_eq!(out["results"][0]["series"], 1);
}
