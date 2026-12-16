//! The on-disk store: one directory per simulator environment, a shared package cache, and the small files that say
//! what is installed and what is happening. Everything lives under one root (the server's data directory), so the
//! server and the CLI see the same installs. Locks are kernel `flock`s, so they release themselves if a process dies.

use crate::error::SimError;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a non-blocking lock attempt keeps retrying a conflict before it reports the lock as busy.
const LOCK_RETRY: Duration = Duration::from_millis(100);

/// Longest check output kept in a receipt. The start is kept: that is where versions are printed.
pub const MAX_CHECK_OUTPUT_CHARS: usize = 2000;

/// Where the store lives and where each kind of file goes. Cheap to clone; it holds only the root.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    /// A store rooted at `root`. Nothing is created until [`Store::ensure_dirs`].
    pub fn new(root: PathBuf) -> Self {
        Store { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The conda prefix of one simulator.
    pub fn env_dir(&self, id: &str) -> PathBuf {
        self.root.join("envs").join(id)
    }

    /// The receipt written last by a successful install, inside the environment.
    pub fn receipt_path(&self, id: &str) -> PathBuf {
        self.env_dir(id).join(".physical-sim.json")
    }

    pub fn lock_path(&self, id: &str) -> PathBuf {
        self.root.join("locks").join(format!("{id}.lock"))
    }

    pub fn progress_path(&self, id: &str) -> PathBuf {
        self.root.join("progress").join(format!("{id}.json"))
    }

    /// Run records and logs, one folder per run.
    pub fn runs_dir(&self) -> PathBuf {
        self.root.join("runs")
    }

    /// The shared package cache that installs link from.
    pub fn pkgs_dir(&self) -> PathBuf {
        self.root.join("pkgs")
    }

    pub fn repodata_dir(&self) -> PathBuf {
        self.root.join("repodata")
    }

    /// The outcome of the last install of each simulator, `installs/<id>.json`.
    pub fn install_record_path(&self, id: &str) -> PathBuf {
        self.root.join("installs").join(format!("{id}.json"))
    }

    /// The lock that serializes the parallel-runs count, its record write and its spawn across processes.
    pub fn runs_gate_path(&self) -> PathBuf {
        self.root.join("locks").join("runs.gate")
    }

    /// Creates the folders the layout needs. Safe to call often.
    pub fn ensure_dirs(&self) -> Result<(), SimError> {
        for dir in [
            self.root.join("envs"),
            self.pkgs_dir(),
            self.repodata_dir(),
            self.root.join("locks"),
            self.root.join("progress"),
            self.root.join("installs"),
            self.runs_dir(),
        ] {
            fs::create_dir_all(&dir).map_err(|e| SimError::io_at(&dir, e))?;
        }
        Ok(())
    }
}

/// What an install is doing, as written to `progress/<id>.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Resolving,
    Downloading,
    Linking,
    /// Installing the entry's PyPI packages.
    Pypi,
    /// Building the entry from source.
    Building,
    Checking,
}

/// Live progress of an install. Written at most about twice a second, and removed when the install ends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub phase: Phase,
    pub packages_total: u64,
    pub packages_done: u64,
    pub bytes_total: u64,
    pub bytes_done: u64,
    pub started_at: String,
    pub updated_at: String,
    pub pid: u32,
}

/// One package in a receipt: what the solver chose and where it came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledPackage {
    pub name: String,
    pub version: String,
    pub build: String,
    pub url: String,
    pub sha256: Option<String>,
}

/// The record that makes an environment count as installed. Written last, atomically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub id: String,
    /// The catalog version the install was made from. A different one in the catalog makes the install outdated.
    pub catalog_version: String,
    pub specs: Vec<String>,
    pub packages: Vec<InstalledPackage>,
    pub installed_at: String,
    /// The start of the smoke check output, at most [`MAX_CHECK_OUTPUT_CHARS`] characters.
    pub check_output: String,
    /// Unique bytes of the environment: each inode counted once, so hardlinks inside it are not double counted.
    /// Files it shares with the package cache are included here; see `exclusive_bytes`.
    pub size_bytes: u64,
    /// Bytes of the files whose every link is inside this environment. Uninstalling frees at least these.
    /// Receipts written before this field existed read as 0.
    #[serde(default)]
    pub exclusive_bytes: u64,
}

/// The outcome of the last install of a simulator, written to `installs/<id>.json` whether it worked or not. It
/// survives the tool call that started the install, so a failure that happened after the call returned is still
/// visible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastInstall {
    pub started_at: String,
    pub ended_at: String,
    pub outcome: InstallOutcome,
    /// The error the install failed with, in the words the agent or person sees. `None` when it installed.
    pub error: Option<String>,
    /// The process that ran the install.
    pub pid: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallOutcome {
    Installed,
    Failed,
}

/// Disk use of the store. Each inode is counted once, so a file that the cache and an environment both hold (a
/// hardlink) adds its bytes once to `total_unique_bytes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskUsage {
    /// Unique bytes under `envs/`.
    pub envs_bytes: u64,
    /// Unique bytes under `pkgs/` and `repodata/` that no environment also holds.
    pub cache_bytes: u64,
    /// `envs_bytes + cache_bytes`: what the store takes on disk, with shared files counted once.
    pub total_unique_bytes: u64,
}

/// Disk use of everything under the store root (environments, package cache and repodata).
pub fn disk_usage(store: &Store) -> DiskUsage {
    let mut envs = Census::default();
    envs.add_tree(&store.root().join("envs"));
    let mut cache = Census::default();
    cache.add_tree(&store.pkgs_dir());
    cache.add_tree(&store.repodata_dir());
    let envs_bytes = envs.bytes();
    let cache_bytes = cache.bytes_not_in(&envs);
    DiskUsage {
        envs_bytes,
        cache_bytes,
        total_unique_bytes: envs_bytes + cache_bytes,
    }
}

/// Unique bytes and exclusive bytes of one folder: `(size_bytes, exclusive_bytes)`.
pub(crate) fn tree_sizes(dir: &Path) -> (u64, u64) {
    let mut census = Census::default();
    census.add_tree(dir);
    (census.bytes(), census.exclusive_bytes())
}

/// The files under one or more folders, by inode. Hardlinks share an inode, so each file's bytes are counted once.
#[derive(Default)]
pub(crate) struct Census {
    files: HashMap<(u64, u64), CensusFile>,
}

struct CensusFile {
    size: u64,
    /// Hard links the inode has on disk, from its metadata.
    links: u64,
    /// How many of those links were found under the folders added to this census.
    seen: u64,
}

impl Census {
    /// Adds every file under `dir`. Symbolic links are counted as files of their own size and not followed.
    pub(crate) fn add_tree(&mut self, dir: &Path) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                self.add_tree(&path);
                continue;
            }
            let file = self
                .files
                .entry((meta.dev(), meta.ino()))
                .or_insert(CensusFile {
                    size: meta.len(),
                    links: meta.nlink(),
                    seen: 0,
                });
            file.seen += 1;
        }
    }

    /// The unique bytes of everything added.
    pub(crate) fn bytes(&self) -> u64 {
        self.files.values().map(|f| f.size).sum()
    }

    /// The bytes of inodes whose every link was added: removing those folders frees them.
    pub(crate) fn exclusive_bytes(&self) -> u64 {
        self.files
            .values()
            .filter(|f| f.seen >= f.links)
            .map(|f| f.size)
            .sum()
    }

    /// The bytes of the inodes this census holds that `other` does not.
    pub(crate) fn bytes_not_in(&self, other: &Census) -> u64 {
        self.files
            .iter()
            .filter(|(key, _)| !other.files.contains_key(key))
            .map(|(_, f)| f.size)
            .sum()
    }
}

/// The cross-process gate around the parallel-runs count, the record write and the spawn of a run. A blocking
/// `flock`, held only for those few steps.
#[derive(Debug)]
pub(crate) struct RunsGate {
    _file: File,
}

impl RunsGate {
    pub(crate) fn take(store: &Store) -> Result<RunsGate, SimError> {
        let path = store.runs_gate_path();
        let file = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| SimError::io_at(&path, e))?;
        loop {
            // SAFETY: flock(2) on a descriptor we own; it touches no memory of ours.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                return Ok(RunsGate { _file: file });
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(SimError::io_at(&path, err));
            }
        }
    }
}

/// Writes the outcome of an install, atomically.
pub(crate) fn write_last_install(
    store: &Store,
    id: &str,
    record: &LastInstall,
) -> Result<(), SimError> {
    let json = serde_json::to_vec_pretty(record).map_err(|e| SimError::Data {
        what: "the install record".into(),
        detail: e.to_string(),
    })?;
    write_atomic(&store.install_record_path(id), &json)
}

/// Reads the last install of a simulator. `None` when there is none, or the file cannot be read.
pub(crate) fn read_last_install(store: &Store, id: &str) -> Option<LastInstall> {
    let text = fs::read_to_string(store.install_record_path(id)).ok()?;
    serde_json::from_str(&text).ok()
}

impl Receipt {
    /// Reads a receipt. `Ok(None)` when there is none; an unreadable file is an error the status reports as broken.
    pub fn read(path: &Path) -> Result<Option<Receipt>, SimError> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(SimError::io_at(path, e)),
        };
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| SimError::Data {
                what: format!("the receipt `{}`", path.display()),
                detail: e.to_string(),
            })
    }

    /// Writes the receipt atomically: a temp file in the same folder is written, synced and renamed over the target,
    /// so a reader sees either no receipt or the whole one.
    pub fn write_atomic(&self, path: &Path) -> Result<(), SimError> {
        let json = serde_json::to_vec_pretty(self).map_err(|e| SimError::Data {
            what: "the receipt".into(),
            detail: e.to_string(),
        })?;
        write_atomic(path, &json)
    }
}

/// Writes `bytes` to `path` through a temp file in the same folder, fsyncs, then renames.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), SimError> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let tmp = dir.join(format!(".{name}.tmp-{}", std::process::id()));
    let result = (|| -> Result<(), SimError> {
        let mut file = File::create(&tmp).map_err(|e| SimError::io_at(&tmp, e))?;
        file.write_all(bytes)
            .map_err(|e| SimError::io_at(&tmp, e))?;
        file.sync_all().map_err(|e| SimError::io_at(&tmp, e))?;
        drop(file);
        fs::rename(&tmp, path).map_err(|e| SimError::io_at(path, e))?;
        // Syncing the folder makes the rename itself durable.
        File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| SimError::io_at(dir, e))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Reads a progress file. Missing or unreadable is `None`: a half-written file is not worth an error.
pub(crate) fn read_progress(path: &Path) -> Option<Progress> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Why a lock could not be taken.
#[derive(Debug)]
pub enum LockError {
    /// Another process holds a conflicting lock right now.
    Busy {
        id: String,
    },
    Io(SimError),
}

impl From<LockError> for SimError {
    /// The generic wording. Callers that know more (an uninstall, a run) build their own `Busy` message.
    fn from(err: LockError) -> Self {
        match err {
            LockError::Busy { id } => SimError::Busy {
                what: "being installed or used by a run; wait for it, or cancel the run with `cancel_simulation`"
                    .into(),
                id,
            },
            LockError::Io(e) => e,
        }
    }
}

/// A `flock` on `locks/<id>.lock`. Install and uninstall take it exclusive; each run takes it shared. The lock is
/// released when this value is dropped, or by the kernel if the process dies.
#[derive(Debug)]
pub struct SimLock {
    _file: File,
}

impl SimLock {
    /// Takes the lock exclusively without waiting. Fails with `Busy` if anyone else holds any lock on `id`.
    pub fn exclusive_nonblocking(store: &Store, id: &str) -> Result<SimLock, LockError> {
        Self::take(store, id, libc::LOCK_EX)
    }

    /// Takes the lock shared without waiting. Fails with `Busy` only while an exclusive holder exists.
    pub fn shared_nonblocking(store: &Store, id: &str) -> Result<SimLock, LockError> {
        Self::take(store, id, libc::LOCK_SH)
    }

    fn take(store: &Store, id: &str, mode: libc::c_int) -> Result<SimLock, LockError> {
        let path = store.lock_path(id);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| LockError::Io(SimError::io_at(dir, e)))?;
        }
        let file = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| LockError::Io(SimError::io_at(&path, e)))?;
        // A child process forked while this descriptor is open holds a copy of it until it execs, and the lock is
        // held through that copy. A lock released a moment ago can therefore look busy for a few milliseconds, so a
        // refusal is retried briefly before it counts. A real conflict is refused after the same short wait.
        let deadline = Instant::now() + LOCK_RETRY;
        loop {
            // SAFETY: flock(2) on a descriptor we own; it touches no memory of ours.
            let rc = unsafe { libc::flock(file.as_raw_fd(), mode | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(SimLock { _file: file });
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::WouldBlock {
                return Err(LockError::Io(SimError::io_at(&path, err)));
            }
            if Instant::now() >= deadline {
                return Err(LockError::Busy { id: id.to_string() });
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Keeps the first `MAX_CHECK_OUTPUT_CHARS` characters of `text`.
pub(crate) fn truncate_output(text: &str) -> String {
    text.chars().take(MAX_CHECK_OUTPUT_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sims"));
        store.ensure_dirs().unwrap();
        (dir, store)
    }

    fn receipt() -> Receipt {
        Receipt {
            id: "calculix".into(),
            catalog_version: "2.24".into(),
            specs: vec!["calculix ==2.24".into()],
            packages: vec![InstalledPackage {
                name: "calculix".into(),
                version: "2.24".into(),
                build: "h1".into(),
                url: "https://example.invalid/calculix.conda".into(),
                sha256: Some("ab".into()),
            }],
            installed_at: "2026-12-08T10:00:00+00:00".into(),
            check_output: "CalculiX Version 2.24".into(),
            size_bytes: 42,
            exclusive_bytes: 7,
        }
    }

    #[test]
    fn receipt_round_trips_through_an_atomic_write() {
        let (_dir, store) = store();
        let path = store.receipt_path("calculix");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        receipt().write_atomic(&path).unwrap();
        assert_eq!(Receipt::read(&path).unwrap(), Some(receipt()));
        // No temp file is left behind next to the receipt.
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn missing_receipt_is_none_and_garbage_is_an_error() {
        let (_dir, store) = store();
        let path = store.receipt_path("calculix");
        assert_eq!(Receipt::read(&path).unwrap(), None);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{not json").unwrap();
        assert!(matches!(Receipt::read(&path), Err(SimError::Data { .. })));
    }

    #[test]
    fn exclusive_lock_blocks_shared_and_exclusive() {
        let (_dir, store) = store();
        let held = SimLock::exclusive_nonblocking(&store, "calculix").unwrap();
        assert!(matches!(
            SimLock::shared_nonblocking(&store, "calculix"),
            Err(LockError::Busy { .. })
        ));
        assert!(matches!(
            SimLock::exclusive_nonblocking(&store, "calculix"),
            Err(LockError::Busy { .. })
        ));
        drop(held);
        assert!(SimLock::exclusive_nonblocking(&store, "calculix").is_ok());
    }

    #[test]
    fn shared_locks_coexist_but_block_exclusive() {
        let (_dir, store) = store();
        let a = SimLock::shared_nonblocking(&store, "gmsh").unwrap();
        let b = SimLock::shared_nonblocking(&store, "gmsh").unwrap();
        assert!(matches!(
            SimLock::exclusive_nonblocking(&store, "gmsh"),
            Err(LockError::Busy { .. })
        ));
        drop((a, b));
        assert!(SimLock::exclusive_nonblocking(&store, "gmsh").is_ok());
    }

    #[test]
    fn output_is_truncated_to_the_limit() {
        let long = "x".repeat(MAX_CHECK_OUTPUT_CHARS + 10);
        assert_eq!(
            truncate_output(&long).chars().count(),
            MAX_CHECK_OUTPUT_CHARS
        );
    }
}

#[cfg(test)]
mod census_tests {
    use super::*;

    #[test]
    fn a_hardlink_is_counted_once_and_is_not_exclusive_to_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sims"));
        store.ensure_dirs().unwrap();
        let cached = store.pkgs_dir().join("pkg/lib.so");
        fs::create_dir_all(cached.parent().unwrap()).unwrap();
        fs::write(&cached, vec![0u8; 1000]).unwrap();
        let linked = store.env_dir("gmsh").join("lib/lib.so");
        fs::create_dir_all(linked.parent().unwrap()).unwrap();
        fs::hard_link(&cached, &linked).unwrap();
        fs::write(store.env_dir("gmsh").join("own.txt"), vec![0u8; 10]).unwrap();

        assert_eq!(tree_sizes(&store.env_dir("gmsh")), (1010, 10));
        assert_eq!(
            disk_usage(&store),
            DiskUsage {
                envs_bytes: 1010,
                cache_bytes: 0,
                total_unique_bytes: 1010,
            }
        );
    }

    #[test]
    fn disk_usage_counts_a_file_that_only_the_cache_holds_as_cache() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sims"));
        store.ensure_dirs().unwrap();
        fs::write(store.pkgs_dir().join("only-cached"), vec![0u8; 400]).unwrap();
        fs::create_dir_all(store.env_dir("gmsh")).unwrap();
        fs::write(store.env_dir("gmsh").join("own"), vec![0u8; 100]).unwrap();
        let usage = disk_usage(&store);
        assert_eq!(usage.envs_bytes, 100);
        assert_eq!(usage.cache_bytes, 400);
        assert_eq!(usage.total_unique_bytes, 500);
    }
}
