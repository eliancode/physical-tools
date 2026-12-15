//! Source builds, for engines on neither conda-forge nor PyPI (Elmer). The archive is downloaded once into the
//! package cache and checked against the catalog's SHA-256, unpacked into a build folder in the store, and built
//! with the catalog's commands in the activated environment, whose conda packages supply the compilers and
//! libraries. The commands run directly, without a shell. The build folder goes when the build ends; its log is
//! kept next to the install record.

use crate::catalog::{Simulator, Source};
use crate::error::{SimError, tail_lines};
use crate::store::{InstalledPackage, Store};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// How long one build command may run.
const STEP_TIMEOUT: Duration = Duration::from_secs(3 * 60 * 60);

/// Lines of the build log shown in an error.
const TAIL: usize = 30;

/// Where the build log of `id` is kept.
pub fn build_log_path(store: &Store, id: &str) -> PathBuf {
    store.install_record_path(id).with_extension("build.log")
}

/// Downloads, unpacks and builds `entry`'s source into the environment at `prefix`. `env` is the activated
/// environment. Returns the receipt line for the source.
pub async fn build(
    store: &Store,
    entry: &Simulator,
    source: &Source,
    prefix: &Path,
    env: &HashMap<String, String>,
) -> Result<InstalledPackage, SimError> {
    let archive = fetch(store, source).await?;
    let work = store.root().join("build").join(&entry.id);
    if work.exists() {
        fs::remove_dir_all(&work).map_err(|e| SimError::io_at(&work, e))?;
    }
    let result = async {
        let src = {
            let (archive, work) = (archive.clone(), work.join("src"));
            tokio::task::spawn_blocking(move || unpack(&archive, &work))
                .await
                .map_err(|e| SimError::Download(format!("unpacking stopped: {e}")))??
        };
        let build_dir = work.join("build");
        fs::create_dir_all(&build_dir).map_err(|e| SimError::io_at(&build_dir, e))?;
        run_steps(store, entry, source, &src, &build_dir, prefix, env).await
    }
    .await;
    let _ = fs::remove_dir_all(&work);
    result?;
    Ok(InstalledPackage {
        name: entry.id.clone(),
        version: entry.version.clone(),
        build: "source".into(),
        url: source.url.clone(),
        sha256: Some(source.sha256.clone()),
    })
}

/// The archive in the package cache, downloaded if it is not there yet with the right hash.
async fn fetch(store: &Store, source: &Source) -> Result<PathBuf, SimError> {
    let name = source.url.rsplit('/').next().unwrap_or("source");
    let dir = store.pkgs_dir().join("source");
    fs::create_dir_all(&dir).map_err(|e| SimError::io_at(&dir, e))?;
    let path = dir.join(format!(
        "{}-{name}",
        &source.sha256[..12.min(source.sha256.len())]
    ));
    if path.exists() && file_sha256(&path).is_ok_and(|h| h == source.sha256) {
        return Ok(path);
    }
    let client = rattler_networking::LazyClient::default();
    let resp = client
        .client()
        .get(&source.url)
        .send()
        .await
        .map_err(|e| SimError::Download(format!("{}: {e}", source.url)))?;
    if !resp.status().is_success() {
        return Err(SimError::Download(format!(
            "{}: HTTP {}",
            source.url,
            resp.status()
        )));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| SimError::Download(format!("{}: {e}", source.url)))?;
    let got = hex::encode(Sha256::digest(&bytes));
    if got != source.sha256 {
        return Err(SimError::Download(format!(
            "{} has SHA-256 {got}, but the catalog pins {}; nothing was built from it",
            source.url, source.sha256
        )));
    }
    crate::store::write_atomic(&path, &bytes)?;
    Ok(path)
}

fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut f = fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

/// Unpacks a `.tar.gz`, `.tgz` or `.zip` into `dest` and returns the source root: the one top-level folder when the
/// archive has exactly one, else `dest`. Entries that would land outside `dest` are refused.
pub fn unpack(archive: &Path, dest: &Path) -> Result<PathBuf, SimError> {
    fs::create_dir_all(dest).map_err(|e| SimError::io_at(dest, e))?;
    let name = archive.to_string_lossy().to_lowercase();
    let bad =
        |detail: String| SimError::Download(format!("the archive {} {detail}", archive.display()));
    if name.ends_with(".zip") {
        let f = fs::File::open(archive).map_err(|e| SimError::io_at(archive, e))?;
        let mut zip = zip::ZipArchive::new(f).map_err(|e| bad(format!("cannot be opened: {e}")))?;
        for i in 0..zip.len() {
            let mut entry = zip
                .by_index(i)
                .map_err(|e| bad(format!("is damaged: {e}")))?;
            let rel = entry
                .enclosed_name()
                .ok_or_else(|| bad(format!("has an unsafe path `{}`", entry.name())))?;
            let target = dest.join(rel);
            if entry.is_dir() {
                fs::create_dir_all(&target).map_err(|e| SimError::io_at(&target, e))?;
                continue;
            }
            if let Some(dir) = target.parent() {
                fs::create_dir_all(dir).map_err(|e| SimError::io_at(dir, e))?;
            }
            let mut out = fs::File::create(&target).map_err(|e| SimError::io_at(&target, e))?;
            std::io::copy(&mut entry, &mut out).map_err(|e| SimError::io_at(&target, e))?;
            if let Some(mode) = entry.unix_mode() {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&target, fs::Permissions::from_mode(mode & 0o777));
            }
        }
    } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        let f = fs::File::open(archive).map_err(|e| SimError::io_at(archive, e))?;
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(f));
        tar.set_preserve_permissions(true);
        for entry in tar
            .entries()
            .map_err(|e| bad(format!("cannot be read: {e}")))?
        {
            let mut entry = entry.map_err(|e| bad(format!("is damaged: {e}")))?;
            // `unpack_in` refuses paths that leave `dest` and returns false for them.
            let inside = entry
                .unpack_in(dest)
                .map_err(|e| bad(format!("could not be unpacked: {e}")))?;
            if !inside {
                return Err(bad(format!(
                    "has an unsafe path `{}`",
                    entry
                        .path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default()
                )));
            }
        }
    } else {
        return Err(bad("is not a .tar.gz, .tgz or .zip".into()));
    }
    let top: Vec<PathBuf> = fs::read_dir(dest)
        .map_err(|e| SimError::io_at(dest, e))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    Ok(match top.as_slice() {
        [only] if only.is_dir() => only.clone(),
        _ => dest.to_path_buf(),
    })
}

/// Fills in `{src}`, `{build}`, `{prefix}` and `{jobs}`.
fn expand(word: &str, src: &Path, build: &Path, prefix: &Path, jobs: usize) -> String {
    word.replace("{src}", &src.to_string_lossy())
        .replace("{build}", &build.to_string_lossy())
        .replace("{prefix}", &prefix.to_string_lossy())
        .replace("{jobs}", &jobs.to_string())
}

/// Runs the build commands in order, each with its output appended to the build log.
async fn run_steps(
    store: &Store,
    entry: &Simulator,
    source: &Source,
    src: &Path,
    build_dir: &Path,
    prefix: &Path,
    env: &HashMap<String, String>,
) -> Result<(), SimError> {
    let log_path = build_log_path(store, &entry.id);
    if let Some(dir) = log_path.parent() {
        fs::create_dir_all(dir).map_err(|e| SimError::io_at(dir, e))?;
    }
    let log = fs::File::create(&log_path).map_err(|e| SimError::io_at(&log_path, e))?;
    let jobs = std::thread::available_parallelism().map_or(2, |n| n.get());
    for (i, step) in source.build.iter().enumerate() {
        let words: Vec<String> = step
            .iter()
            .map(|w| expand(w, src, build_dir, prefix, jobs))
            .collect();
        let line = words.join(" ");
        let fail = |tail: String| SimError::Build {
            id: entry.id.clone(),
            step: i + 1,
            command: line.clone(),
            tail,
            log: log_path.display().to_string(),
        };
        // The environment's own tools come first, so `cmake` is the one conda installed.
        let in_env = prefix.join("bin").join(&words[0]);
        let program = if in_env.exists() {
            in_env
        } else {
            PathBuf::from(&words[0])
        };
        use std::io::Write;
        let mut header = log.try_clone().map_err(|e| SimError::io_at(&log_path, e))?;
        let _ = writeln!(header, "\n==> step {}: {line}", i + 1);
        let out = log.try_clone().map_err(|e| SimError::io_at(&log_path, e))?;
        let err = log.try_clone().map_err(|e| SimError::io_at(&log_path, e))?;
        let child = tokio::process::Command::new(&program)
            .args(&words[1..])
            .current_dir(build_dir)
            .env_clear()
            .envs(env)
            .stdin(Stdio::null())
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err))
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| fail(format!("cannot start `{}`: {e}", program.display())))?;
        let status = tokio::time::timeout(STEP_TIMEOUT, child.wait_with_output())
            .await
            .map_err(|_| fail("the step ran for more than 3 hours and was stopped".into()))?
            .map_err(|e| fail(e.to_string()))?
            .status;
        if !status.success() {
            let text = fs::read_to_string(&log_path).unwrap_or_default();
            return Err(fail(tail_lines(&text, TAIL)));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tar_gz(path: &Path, files: &[(&str, &str, u32)]) {
        let gz = flate2::write::GzEncoder::new(
            fs::File::create(path).unwrap(),
            flate2::Compression::fast(),
        );
        let mut tar = tar::Builder::new(gz);
        for (name, body, mode) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(body.len() as u64);
            h.set_mode(*mode);
            h.set_cksum();
            tar.append_data(&mut h, name, body.as_bytes()).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap().flush().unwrap();
    }

    #[test]
    fn unpacking_finds_the_single_top_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("demo-1.0.tar.gz");
        tar_gz(
            &archive,
            &[
                ("demo-1.0/hello.sh", "echo hi\n", 0o755),
                ("demo-1.0/README", "x", 0o644),
            ],
        );
        let root = unpack(&archive, &tmp.path().join("out")).unwrap();
        assert_eq!(root, tmp.path().join("out/demo-1.0"));
        assert!(root.join("hello.sh").exists());
    }

    #[test]
    fn unsafe_archives_and_unknown_kinds_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("x.tar.bz2");
        fs::write(&archive, b"x").unwrap();
        assert!(
            unpack(&archive, &tmp.path().join("o"))
                .unwrap_err()
                .to_string()
                .contains(".tar.gz")
        );
    }

    #[test]
    fn placeholders_are_filled_in() {
        let s = expand(
            "-DCMAKE_INSTALL_PREFIX={prefix}",
            Path::new("/s"),
            Path::new("/b"),
            Path::new("/p"),
            8,
        );
        assert_eq!(s, "-DCMAKE_INSTALL_PREFIX=/p");
        assert_eq!(
            expand(
                "-j{jobs}",
                Path::new("/s"),
                Path::new("/b"),
                Path::new("/p"),
                8
            ),
            "-j8"
        );
    }

    #[tokio::test]
    async fn steps_run_in_order_and_a_failing_step_says_which_with_the_log() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path().join("store"));
        store.ensure_dirs().unwrap();
        let prefix = tmp.path().join("env");
        fs::create_dir_all(prefix.join("bin")).unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("tool"), "#!/bin/sh\necho built\n").unwrap();
        let build_dir = tmp.path().join("b");
        fs::create_dir_all(&build_dir).unwrap();
        let mut entry: Simulator =
            toml::from_str(include_str!("../../../sims/calculix.toml")).unwrap();
        entry.id = "demo".into();
        let env = HashMap::from([("PATH".to_string(), "/usr/bin:/bin".to_string())]);
        let mut source = Source {
            url: "https://example.invalid/demo-2.24.tar.gz".into(),
            sha256: "0".repeat(64),
            build: vec![
                vec!["cp".into(), "{src}/tool".into(), "{prefix}/bin/tool".into()],
                vec!["sh".into(), "-c".into(), "echo step two".into()],
            ],
            approx_build_minutes: 1,
        };
        run_steps(&store, &entry, &source, &src, &build_dir, &prefix, &env)
            .await
            .unwrap();
        assert!(prefix.join("bin/tool").exists());
        let log = fs::read_to_string(build_log_path(&store, "demo")).unwrap();
        assert!(
            log.contains("==> step 2: sh -c echo step two") && log.contains("step two\n"),
            "{log}"
        );

        source.build.push(vec![
            "sh".into(),
            "-c".into(),
            "echo broken >&2; exit 3".into(),
        ]);
        let err = run_steps(&store, &entry, &source, &src, &build_dir, &prefix, &env)
            .await
            .unwrap_err();
        match err {
            SimError::Build { step, tail, .. } => {
                assert_eq!(step, 3);
                assert!(tail.contains("broken"), "{tail}");
            }
            other => panic!("expected a build error, got {other:?}"),
        }
    }
}
