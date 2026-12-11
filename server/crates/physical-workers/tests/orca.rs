//! OrcaSlicer with a fake `orca` CLI (a shell script that acts as the CLI does: it writes `plate_1.gcode` from the
//! settings it was given). The model's contents pick its behaviour: `FAIL` exits 3, `HANG` sleeps past the timeout,
//! `STABILITY` warns in result.json, anything else slices.

use async_trait::async_trait;
use bytes::Bytes;
use physical_store::{BlobStore, Result as StoreResult, StoreError};
use physical_types::BlobRef;
use physical_workers::{OrcaConfig, OrcaSlicer, Quality, SliceRequest, Slicer, WorkerError};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// An in-memory blob store that keeps real files, so `local_path` works for the slicer.
struct MemBlobs {
    dir: tempfile::TempDir,
    map: Mutex<HashMap<String, Bytes>>,
}

impl MemBlobs {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            map: Mutex::default(),
        }
    }

    fn text(&self, r: &BlobRef) -> String {
        String::from_utf8(self.map.lock().unwrap()[&r.sha256].to_vec()).unwrap()
    }
}

#[async_trait]
impl BlobStore for MemBlobs {
    async fn put(
        &self,
        data: Bytes,
        name: Option<String>,
        media_type: Option<String>,
    ) -> StoreResult<BlobRef> {
        let sha = hex::encode(Sha256::digest(&data));
        std::fs::write(self.dir.path().join(&sha), &data)
            .map_err(|e| StoreError::Other(e.to_string()))?;
        let size = data.len() as u64;
        self.map.lock().unwrap().insert(sha.clone(), data);
        Ok(BlobRef {
            sha256: sha,
            size,
            name,
            media_type,
        })
    }

    async fn get(&self, sha256: &str) -> StoreResult<Bytes> {
        self.map
            .lock()
            .unwrap()
            .get(sha256)
            .cloned()
            .ok_or_else(|| StoreError::NotFound(sha256.into()))
    }

    async fn exists(&self, sha256: &str) -> StoreResult<bool> {
        Ok(self.map.lock().unwrap().contains_key(sha256))
    }

    async fn local_path(&self, sha256: &str) -> StoreResult<PathBuf> {
        let p = self.dir.path().join(sha256);
        if p.is_file() {
            Ok(p)
        } else {
            Err(StoreError::NotFound(sha256.into()))
        }
    }
}

const FAKE_ORCA: &str = r#"#!/bin/sh
# Fake OrcaSlicer CLI. Pass 1 (--assemble) reads the model and settings; pass 2 (--slice) writes plate_1.gcode.
outdir=""; settings=""; filament=""; slice=""; last=""; prev=""
for a in "$@"; do
  case "$prev" in
    --outputdir) outdir="$a";;
    --load-settings) settings="$a";;
    --load-filaments) filament="$a";;
  esac
  [ "$a" = "--slice" ] && slice=1
  prev="$a"; last="$a"
done
if [ -z "$slice" ]; then
  if grep -q FAIL "$last"; then echo "bad model" >&2; exit 3; fi
  if grep -q HANG "$last"; then sleep 30; fi
  machine="${settings%%;*}"; process="${settings#*;}"
  { cat "$last"; echo; cat "$outdir/$machine" "$outdir/$process" "$outdir/$filament"; } > "$outdir/project.3mf"
  echo "assembled"
  exit 0
fi
if grep -q STABILITY "$outdir/project.3mf"; then
  echo '{"error_string":"","warnings":[{"text":"Some objects are floating"}]}' > "$outdir/result.json"
fi
{ echo "; fake orca gcode"; cat "$outdir/project.3mf"; } > "$outdir/plate_1.gcode"
echo "sliced"
exit 0
"#;

/// A fake `orca` in a directory of its own; returns the path to the script.
fn fake_orca(dir: &Path) -> PathBuf {
    let p = dir.join("orca");
    std::fs::write(&p, FAKE_ORCA).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

struct Harness {
    blobs: Arc<MemBlobs>,
    slicer: OrcaSlicer,
    _bin: tempfile::TempDir,
    work: PathBuf,
}

fn harness_with(binary: Option<PathBuf>, timeout: Duration) -> Harness {
    let blobs = Arc::new(MemBlobs::new());
    let bin = tempfile::tempdir().unwrap();
    let work = bin.path().join("work");
    let binary = binary.or_else(|| Some(fake_orca(bin.path())));
    let slicer = OrcaSlicer::new(
        blobs.clone(),
        OrcaConfig {
            binary,
            work_root: work.clone(),
            timeout,
        },
    );
    Harness {
        blobs,
        slicer,
        _bin: bin,
        work,
    }
}

async fn model(blobs: &MemBlobs, body: &str) -> BlobRef {
    blobs
        .put(
            Bytes::from(body.to_owned()),
            Some("part.stl".into()),
            Some("model/stl".into()),
        )
        .await
        .unwrap()
}

fn request(model: BlobRef) -> SliceRequest {
    SliceRequest {
        model,
        preset_family: "elegoo-cc2".into(),
        material: "PLA".into(),
        quality: Quality::Fine,
        supports: false,
        overrides: BTreeMap::new(),
    }
}

#[tokio::test]
async fn a_slice_writes_gcode_back_to_the_blob_store() {
    let h = harness_with(None, Duration::from_secs(20));
    let m = model(&h.blobs, "OK solid part").await;
    let out = h.slicer.slice(request(m)).await.unwrap();
    assert_eq!(out.gcode.media_type.as_deref(), Some("text/x.gcode"));
    assert_eq!(out.gcode.name.as_deref(), Some("part.gcode"));
    let text = h.blobs.text(&out.gcode);
    assert!(text.starts_with("; fake orca gcode"), "{text}");
    assert!(text.contains("OK solid part"), "the model went to Orca");
    assert!(out.log.contains("orca pass 2"), "{}", out.log);
    assert!(
        !h.work.exists() || std::fs::read_dir(&h.work).unwrap().next().is_none(),
        "the work directory is cleaned up"
    );
}

#[tokio::test]
async fn the_printers_presets_reach_orca() {
    let h = harness_with(None, Duration::from_secs(20));
    let m = model(&h.blobs, "OK").await;
    let text = h
        .blobs
        .text(&h.slicer.slice(request(m)).await.unwrap().gcode);
    assert!(
        text.contains("Elegoo Centauri Carbon 2 0.4 nozzle"),
        "the machine preset is in the file"
    );
    assert!(
        text.contains("\"layer_height\": \"0.12\""),
        "the fine process preset is in the file"
    );
    assert!(
        text.contains("\"outer_wall_speed\": \"60\""),
        "the fine tuning is in the file"
    );
}

#[tokio::test]
async fn overrides_are_applied_last() {
    let h = harness_with(None, Duration::from_secs(20));
    let m = model(&h.blobs, "OK").await;
    let mut req = request(m);
    req.overrides
        .insert("outer_wall_speed".into(), "150".into());
    req.overrides
        .insert("nozzle_temperature".into(), "205".into());
    let text = h.blobs.text(&h.slicer.slice(req).await.unwrap().gcode);
    assert!(text.contains("\"outer_wall_speed\": \"150\""), "{text}");
    assert!(
        !text.contains("\"outer_wall_speed\": \"60\""),
        "the tuned value must be replaced"
    );
    assert!(
        text.contains("\"nozzle_temperature\": [\n    \"205\"\n  ]"),
        "{text}"
    );
}

#[tokio::test]
async fn an_unknown_override_is_refused_before_orca_runs() {
    let h = harness_with(None, Duration::from_secs(20));
    let m = model(&h.blobs, "OK").await;
    let mut req = request(m);
    req.overrides.insert("no_such_key".into(), "1".into());
    let err = h.slicer.slice(req).await.unwrap_err();
    assert!(
        matches!(err, WorkerError::Reported(ref s) if s.contains("no_such_key")),
        "{err:?}"
    );
}

#[tokio::test]
async fn orca_exiting_nonzero_is_reported_with_its_exit_code() {
    let h = harness_with(None, Duration::from_secs(20));
    let m = model(&h.blobs, "FAIL please").await;
    let err = h.slicer.slice(request(m)).await.unwrap_err();
    match err {
        WorkerError::Reported(s) => {
            assert!(s.contains("exit 3"), "{s}");
            assert!(
                s.contains("bad model"),
                "the last output is in the message: {s}"
            );
        }
        other => panic!("expected Reported, got {other:?}"),
    }
}

#[tokio::test]
async fn a_pass_that_outlives_the_timeout_is_killed() {
    let h = harness_with(None, Duration::from_millis(400));
    let m = model(&h.blobs, "HANG").await;
    let started = Instant::now();
    let err = h.slicer.slice(request(m)).await.unwrap_err();
    assert!(matches!(err, WorkerError::Timeout(_)), "{err:?}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the 30 s sleep must be killed, not waited for: took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a_missing_binary_is_unavailable_with_how_to_install_it() {
    let missing = PathBuf::from("/nonexistent/orca-slicer-for-tests");
    let h = harness_with(Some(missing), Duration::from_secs(20));
    let m = model(&h.blobs, "OK").await;
    let err = h.slicer.slice(request(m)).await.unwrap_err();
    match err {
        WorkerError::Unavailable(name, why) => {
            assert_eq!(name, "orca");
            assert!(why.contains("does not exist"), "{why}");
            assert!(
                why.contains("AppImage") && why.contains("slicer.orca_path"),
                "{why}"
            );
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
}

#[tokio::test]
async fn a_stability_alert_with_supports_off_fails_the_slice() {
    let h = harness_with(None, Duration::from_secs(20));
    let m = model(&h.blobs, "STABILITY").await;
    let err = h.slicer.slice(request(m)).await.unwrap_err();
    assert!(
        matches!(err, WorkerError::Reported(ref s) if s.contains("floating")),
        "{err:?}"
    );
    let mut with_supports = request(model(&h.blobs, "STABILITY").await);
    with_supports.supports = true;
    h.slicer
        .slice(with_supports)
        .await
        .expect("with supports the same warning is fine");
}

#[tokio::test]
async fn an_unknown_model_format_is_refused() {
    let h = harness_with(None, Duration::from_secs(20));
    let m = h
        .blobs
        .put(
            Bytes::from_static(b"OK"),
            Some("part.step".into()),
            Some("model/step".into()),
        )
        .await
        .unwrap();
    let err = h.slicer.slice(request(m)).await.unwrap_err();
    assert!(
        matches!(err, WorkerError::Reported(ref s) if s.contains("STL")),
        "{err:?}"
    );
}

#[test]
fn the_presets_list_families_materials_and_qualities() {
    let h = harness_with(None, Duration::from_secs(20));
    let fams = h.slicer.presets();
    assert_eq!(fams.len(), 1);
    assert_eq!(fams[0].family, "elegoo-cc2");
    assert!(fams[0].materials.iter().any(|m| m == "PLA-CF"));
    assert_eq!(fams[0].qualities.len(), 6);
    assert_eq!(fams[0].qualities[0], Quality::Fine);
}
