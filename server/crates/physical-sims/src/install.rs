//! Installing, checking, removing and cleaning simulators. An install resolves the catalog's specs against conda-forge
//! with rattler (in process, no pixi, conda or pip), links the packages into the simulator's environment, runs the
//! smoke check in the activated environment, and only then writes the receipt. Until the receipt exists the
//! environment counts as broken, never as installed.

use crate::catalog::{Simulator, host_platform};
use crate::error::{SimError, tail_lines};
use crate::status::{SimStatus, Status};
use crate::store::{
    Census, InstallOutcome, InstalledPackage, LastInstall, LockError, Phase, Progress, Receipt,
    SimLock, Store, read_last_install, read_progress, tree_sizes, truncate_output, write_atomic,
    write_last_install,
};
use rattler::install::{Installer, LinkOptions, Reporter, Transaction};
use rattler::package_cache::PackageCache;
use rattler_conda_types::{
    Channel, ChannelConfig, GenericVirtualPackage, MatchSpec, PrefixRecord, RepoDataRecord, Subdir,
};
use rattler_networking::LazyClient;
use rattler_repodata_gateway::Gateway;
use rattler_shell::activation::{ActivationVariables, Activator, PathModificationBehavior};
use rattler_shell::shell::Bash;
use rattler_solve::{ChannelPriority, SolverImpl, SolverTask, resolvo::Solver};
use rattler_virtual_packages::{VirtualPackage, VirtualPackageOverrides};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the smoke check may run before the install fails.
const CHECK_TIMEOUT: Duration = Duration::from_secs(120);

/// Progress file writes are throttled to this interval, except for phase changes and the end of a download.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);

/// Lines of check output shown in an error message.
const CHECK_TAIL_LINES: usize = 20;

/// The only host environment a run or a check sees, besides what the activation adds. Nothing else is inherited, so
/// secrets in the server's environment (tokens and the like) never reach a simulator.
const BASE_PATH: &str = "/usr/local/bin:/usr/bin:/bin";
const BASE_VARS: [&str; 7] = [
    "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "TERM", "TMPDIR",
];

const MB: u64 = 1024 * 1024;

/// Options of an install.
#[derive(Debug, Clone, Copy, Default)]
pub struct InstallOpts {
    /// Reinstall an installed simulator. Without it, an installed simulator is refused.
    pub force: bool,
}

/// Installs `entry` into the store. `progress` is called with each progress snapshot (throttled to about two per
/// second). On success the receipt is written and returned. On a failed smoke check the environment is left without a
/// receipt, so its status is `broken`.
pub async fn install<P>(
    store: &Store,
    entry: &Simulator,
    opts: InstallOpts,
    progress: P,
) -> Result<Receipt, SimError>
where
    P: Fn(&Progress) + Send + Sync + 'static,
{
    let platform = host_platform().unwrap_or("unknown");
    if !entry.supports_platform(platform) {
        return Err(SimError::UnsupportedPlatform {
            id: entry.id.clone(),
            platform: platform.to_string(),
            supported: entry.platforms.clone(),
        });
    }
    store.ensure_dirs()?;
    let lock = SimLock::exclusive_nonblocking(store, &entry.id).map_err(|e| match e {
        LockError::Busy { id } => SimError::Busy {
            id,
            what: "being installed or used by a run, so it cannot be installed now; wait for that to finish, or \
                   cancel the run with `cancel_simulation`"
                .into(),
        },
        LockError::Io(e) => e,
    })?;

    let status = classify(store, entry);
    if matches!(status, Status::Installed { .. }) && !opts.force {
        return Err(SimError::AlreadyInstalled {
            id: entry.id.clone(),
        });
    }

    // From here on the attempt is recorded, whatever its outcome, so a failure is still visible to `sim info` after
    // the call that started it has returned.
    let started_at = now();
    let result = async {
        prepare(store, entry, &status)?;
        let tracker = Arc::new(Tracker::new(
            store.progress_path(&entry.id),
            Arc::new(progress),
        ));
        tracker.start();
        let result = install_locked(store, entry, &tracker).await;
        // The progress file describes a running install; it goes whether the install worked or not.
        let _ = fs::remove_file(store.progress_path(&entry.id));
        result
    }
    .await;
    record_install(store, entry, &started_at, &result);
    drop(lock);
    result
}

/// Checks the disk and, for an environment that is already there but not usable, removes it. The lock is held.
fn prepare(store: &Store, entry: &Simulator, status: &Status) -> Result<(), SimError> {
    check_disk(free_bytes(store.root())?, entry.approx_size_mb)?;
    match status {
        Status::NotInstalled | Status::Installing { .. } => Ok(()),
        Status::Installed { .. } | Status::Outdated { .. } | Status::Broken { .. } => {
            remove_env(store, &entry.id)
        }
    }
}

/// Writes `installs/<id>.json` with how this attempt ended.
fn record_install(
    store: &Store,
    entry: &Simulator,
    started_at: &str,
    result: &Result<Receipt, SimError>,
) {
    let record = LastInstall {
        started_at: started_at.to_string(),
        ended_at: now(),
        outcome: if result.is_ok() {
            InstallOutcome::Installed
        } else {
            InstallOutcome::Failed
        },
        error: result.as_ref().err().map(|e| e.to_string()),
        pid: std::process::id(),
    };
    if let Err(e) = write_last_install(store, &entry.id, &record) {
        tracing::warn!(
            "cannot record the outcome of the install of {}: {e}",
            entry.id
        );
    }
}

/// The outcome of the last install of a simulator, or `None` when none was recorded.
pub fn last_install(store: &Store, id: &str) -> Option<LastInstall> {
    read_last_install(store, id)
}

async fn install_locked(
    store: &Store,
    entry: &Simulator,
    tracker: &Arc<Tracker>,
) -> Result<Receipt, SimError> {
    let specs = parse_specs(&entry.specs)?;
    let records = resolve(store, entry, specs, tracker).await?;

    tracker.update(true, |st| {
        st.progress.phase = Phase::Downloading;
        st.progress.packages_total = records.len() as u64;
        st.progress.bytes_total = records
            .iter()
            .map(|r| r.package_record.size.unwrap_or(0))
            .sum();
    });
    let env_dir = store.env_dir(&entry.id);
    Installer::new()
        .with_download_client(LazyClient::default())
        .with_package_cache(PackageCache::new(store.pkgs_dir()))
        .with_target_platform(Subdir::Linux64)
        // Files are hardlinked from the cache, on every filesystem. Reflinks would give each file its own inode, and
        // then the sizes and `gc` could not tell what an environment shares with the cache.
        .with_link_options(LinkOptions {
            allow_symbolic_links: None,
            allow_hard_links: Some(true),
            allow_ref_links: Some(false),
        })
        .with_reporter(ReporterHandle(tracker.clone()))
        .install(&env_dir, records.clone())
        .await
        .map_err(|e| SimError::Download(e.to_string()))?;

    let mut packages: Vec<InstalledPackage> = records.iter().map(installed_package).collect();
    if !entry.pypi.is_empty() || entry.source.is_some() {
        let env = {
            let prefix = env_dir.clone();
            tokio::task::spawn_blocking(move || activated_env(&prefix))
                .await
                .map_err(|e| {
                    SimError::io(
                        "activating the environment stopped",
                        std::io::Error::other(e),
                    )
                })??
        };
        if !entry.pypi.is_empty() {
            tracker.update(true, |st| {
                st.progress.phase = Phase::Pypi;
                st.progress.packages_done = 0;
                st.progress.packages_total = 0;
            });
            let t = tracker.clone();
            let installed =
                crate::pypi::install(store, &env_dir, &env, &entry.pypi, move |done, total| {
                    t.update(true, |st| {
                        st.progress.packages_done = done as u64;
                        st.progress.packages_total = total as u64;
                    })
                })
                .await?;
            packages.extend(installed);
        }
        if let Some(source) = &entry.source {
            tracker.update(true, |st| st.progress.phase = Phase::Building);
            packages.push(crate::source::build(store, entry, source, &env_dir, &env).await?);
        }
    }

    tracker.update(true, |st| st.progress.phase = Phase::Checking);
    let output = run_check(&env_dir, entry).await?;

    let (size_bytes, exclusive_bytes) = tree_sizes(&env_dir);
    let receipt = Receipt {
        id: entry.id.clone(),
        catalog_version: entry.version.clone(),
        specs: entry.specs.clone(),
        packages,
        installed_at: now(),
        check_output: truncate_output(&output),
        size_bytes,
        exclusive_bytes,
    };
    receipt.write_atomic(&store.receipt_path(&entry.id))?;
    Ok(receipt)
}

/// Resolves the specs against each channel and returns the packages to install.
async fn resolve(
    store: &Store,
    entry: &Simulator,
    specs: Vec<MatchSpec>,
    tracker: &Tracker,
) -> Result<Vec<RepoDataRecord>, SimError> {
    tracker.update(true, |st| st.progress.phase = Phase::Resolving);
    let config = ChannelConfig::default_with_root_dir(store.root().to_path_buf());
    let gateway = Gateway::builder()
        .with_cache_dir(store.repodata_dir())
        .with_package_cache(PackageCache::new(store.pkgs_dir()))
        .finish();

    // The gateway stamps every record with the channel it came from, so all channels go in one query.
    let channels = entry
        .channels
        .iter()
        .map(|name| {
            Channel::from_str(name, &config)
                .map_err(|e| SimError::Solve(format!("channel `{name}`: {e}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let output = gateway
        .query(channels, [Subdir::Linux64, Subdir::NoArch], specs.clone())
        .recursive(true)
        .execute()
        .await
        .map_err(|e| SimError::Download(format!("fetching the package index: {e}")))?;
    let buckets: Vec<Vec<RepoDataRecord>> = output
        .repodata
        .iter()
        .map(|repodata| repodata.iter().cloned().collect())
        .collect();

    let virtual_packages: Vec<GenericVirtualPackage> =
        VirtualPackage::detect(&VirtualPackageOverrides::default(), None)
            .map_err(|e| {
                SimError::Solve(format!("detecting this machine's virtual packages: {e}"))
            })?
            .into_iter()
            .map(GenericVirtualPackage::from)
            .collect();

    // The solver is CPU-bound; keep it off the async workers.
    let solved = tokio::task::spawn_blocking(move || {
        let mut task: SolverTask<_> = SolverTask::from_iter(buckets.iter());
        task.specs = specs;
        task.virtual_packages = virtual_packages;
        task.channel_priority = ChannelPriority::Strict;
        Solver.solve(task)
    })
    .await
    .map_err(|e| SimError::Solve(format!("the solver task stopped: {e}")))?
    .map_err(|e| SimError::Solve(e.to_string()))?;
    Ok(solved.records)
}

fn parse_specs(specs: &[String]) -> Result<Vec<MatchSpec>, SimError> {
    specs
        .iter()
        .map(|s| {
            MatchSpec::from_str(s, rattler_conda_types::ParseStrictness::Lenient).map_err(|e| {
                SimError::Solve(format!("the spec `{s}` in the catalog is invalid: {e}"))
            })
        })
        .collect()
}

fn installed_package(record: &RepoDataRecord) -> InstalledPackage {
    InstalledPackage {
        name: record.package_record.name.as_normalized().to_string(),
        version: record.package_record.version.to_string(),
        build: record.package_record.build.to_string(),
        url: record.url.to_string(),
        sha256: record.package_record.sha256.map(hex::encode),
    }
}

/// Reporter that feeds rattler's callbacks into the progress tracker. Callbacks are synchronous and frequent, so the
/// tracker only writes the file at most twice a second.
struct ReporterHandle(Arc<Tracker>);

impl Reporter for ReporterHandle {
    fn on_transaction_start(&self, _transaction: &Transaction<PrefixRecord, RepoDataRecord>) {}
    fn on_transaction_operation_start(&self, _operation: usize) {}
    fn on_populate_cache_start(&self, operation: usize, _record: &RepoDataRecord) -> usize {
        operation
    }
    fn on_validate_start(&self, cache_entry: usize) -> usize {
        cache_entry
    }
    fn on_validate_complete(&self, _validate_idx: usize) {}
    fn on_download_start(&self, cache_entry: usize) -> usize {
        cache_entry
    }
    fn on_download_progress(&self, download_idx: usize, progress: u64, _total: Option<u64>) {
        self.0.update(false, |st| {
            st.inflight.insert(download_idx, progress);
        });
    }
    fn on_download_completed(&self, download_idx: usize) {
        self.0.update(false, |st| {
            if let Some(bytes) = st.inflight.remove(&download_idx) {
                st.completed_bytes += bytes;
            }
        });
    }
    fn on_populate_cache_complete(&self, _cache_entry: usize) {}
    fn on_unlink_start(&self, operation: usize, _record: &PrefixRecord) -> usize {
        operation
    }
    fn on_unlink_complete(&self, _index: usize) {}
    fn on_link_start(&self, operation: usize, _record: &RepoDataRecord) -> usize {
        self.0
            .update(false, |st| st.progress.phase = Phase::Linking);
        operation
    }
    fn on_link_complete(&self, _index: usize) {
        self.0.update(false, |st| st.progress.packages_done += 1);
    }
    fn on_transaction_operation_complete(&self, _operation: usize) {}
    fn on_transaction_complete(&self) {}
    fn on_post_link_start(&self, _package_name: &str, _script_path: &str) -> usize {
        0
    }
    fn on_post_link_complete(&self, _index: usize, _success: bool) {}
    fn on_pre_unlink_start(&self, _package_name: &str, _script_path: &str) -> usize {
        0
    }
    fn on_pre_unlink_complete(&self, _index: usize, _success: bool) {}
}

/// Live state of one install, shared by the reporter and the install steps.
struct Tracker {
    path: PathBuf,
    callback: Arc<dyn Fn(&Progress) + Send + Sync>,
    state: Mutex<TrackerState>,
}

struct TrackerState {
    progress: Progress,
    inflight: HashMap<usize, u64>,
    completed_bytes: u64,
    last_write: Option<Instant>,
}

impl Tracker {
    fn new(path: PathBuf, callback: Arc<dyn Fn(&Progress) + Send + Sync>) -> Self {
        let now = now();
        Tracker {
            path,
            callback,
            state: Mutex::new(TrackerState {
                progress: Progress {
                    phase: Phase::Resolving,
                    packages_total: 0,
                    packages_done: 0,
                    bytes_total: 0,
                    bytes_done: 0,
                    started_at: now.clone(),
                    updated_at: now,
                    pid: std::process::id(),
                },
                inflight: HashMap::new(),
                completed_bytes: 0,
                last_write: None,
            }),
        }
    }

    /// Writes the first snapshot so `installing` shows up at once.
    fn start(&self) {
        self.update(true, |_| {});
    }

    /// Applies `change`, then writes and reports the snapshot if `force` or the throttle interval has passed.
    fn update(&self, force: bool, change: impl FnOnce(&mut TrackerState)) {
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        change(&mut st);
        st.progress.bytes_done = st.completed_bytes + st.inflight.values().sum::<u64>();
        st.progress.updated_at = now();
        let due = force
            || st
                .last_write
                .is_none_or(|t| t.elapsed() >= PROGRESS_INTERVAL);
        if !due {
            return;
        }
        st.last_write = Some(Instant::now());
        let snapshot = st.progress.clone();
        // A progress file that cannot be written must not fail the install; the status just shows less.
        let written = serde_json::to_vec(&snapshot)
            .map_err(|e| e.to_string())
            .and_then(|json| write_atomic(&self.path, &json).map_err(|e| e.to_string()));
        if let Err(e) = written {
            tracing::warn!("cannot write the install progress: {e}");
        }
        (self.callback)(&snapshot);
    }
}

/// Runs the smoke check of `entry` in the environment at `prefix`: the program runs with the activated environment
/// and must print `expect` on stdout or stderr. Returns the output, or `CheckFailed` with the last lines of it.
pub async fn run_check(prefix: &Path, entry: &Simulator) -> Result<String, SimError> {
    let env = {
        let prefix = prefix.to_path_buf();
        tokio::task::spawn_blocking(move || activated_env(&prefix))
            .await
            .map_err(|e| SimError::Solve(format!("activation stopped: {e}")))??
    };
    let program = resolve_program(&entry.check.program, &env);
    // A program that could not run reports its reason in the same way as one whose output lacks `expect`.
    let (text, passed) = match run_capture(&program, &entry.check.args, &env, CHECK_TIMEOUT).await {
        Ok(text) => {
            let passed = text.contains(&entry.check.expect);
            (text, passed)
        }
        Err(reason) => (reason, false),
    };
    if passed {
        Ok(text)
    } else {
        Err(SimError::CheckFailed {
            id: entry.id.clone(),
            output: tail_lines(&text, CHECK_TAIL_LINES),
        })
    }
}

/// Runs `program` with a clean environment and returns stdout and stderr together. `Err` holds the reason it did not
/// finish (could not start, timed out) and whatever output it had.
async fn run_capture(
    program: &str,
    args: &[String],
    env: &HashMap<String, String>,
    timeout: Duration,
) -> Result<String, String> {
    use std::process::Stdio;
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    let child = cmd
        .spawn()
        .map_err(|e| format!("`{program}` could not be started: {e}"))?;
    let pid = child.id();
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            Ok(text)
        }
        Ok(Err(e)) => Err(format!("`{program}` failed while running: {e}")),
        Err(_) => {
            kill_group(pid);
            Err(format!(
                "`{program}` did not finish within {} s and was stopped",
                timeout.as_secs()
            ))
        }
    }
}

/// SIGKILL to the process group led by `pid`, so anything the program started dies with it.
fn kill_group(pid: Option<u32>) {
    let Some(pid) = pid.and_then(|p| i32::try_from(p).ok()).filter(|p| *p > 1) else {
        return;
    };
    // SAFETY: kill(2) with a negative pid signals a process group; it touches no memory of ours.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
}

/// Finds `program` in the environment's PATH, so the check runs the environment's copy and not a system one.
fn resolve_program(program: &str, env: &HashMap<String, String>) -> String {
    if program.contains('/') {
        return program.to_string();
    }
    let path = env.get("PATH").map(String::as_str).unwrap_or_default();
    path.split(':')
        .map(|dir| Path::new(dir).join(program))
        .find(|candidate| candidate.is_file())
        .map(|candidate| candidate.to_string_lossy().into_owned())
        .unwrap_or_else(|| program.to_string())
}

/// The environment a run or a check starts with: the base environment (see [`BASE_VARS`]) plus what the environment's
/// activation scripts add, so OpenFOAM's and the others' own setup is honored. If activation fails, the environment
/// falls back to `prefix/bin` first on PATH, with `CONDA_PREFIX` set.
pub fn activated_env(prefix: &Path) -> Result<HashMap<String, String>, SimError> {
    let base = base_env();
    match activate(prefix, &base) {
        Ok(additions) => {
            let mut env = base;
            env.extend(additions);
            Ok(env)
        }
        Err(reason) => {
            tracing::warn!(
                "activation of {} failed, using PATH only: {reason}",
                prefix.display()
            );
            let mut env = base;
            env.insert(
                "PATH".into(),
                format!("{}/bin:{BASE_PATH}", prefix.display()),
            );
            env.insert("CONDA_PREFIX".into(), prefix.display().to_string());
            Ok(env)
        }
    }
}

/// The base environment every simulator process starts from: a fixed PATH and shell, plus the few host variables
/// that programs need to behave (identity, locale, terminal, temp folder). Nothing else from the host.
pub fn base_env() -> HashMap<String, String> {
    let mut env = HashMap::new();
    env.insert("PATH".into(), BASE_PATH.into());
    env.insert("SHELL".into(), "/bin/sh".into());
    for key in BASE_VARS {
        if let Some(value) = std::env::var_os(key) {
            env.insert(key.into(), value.to_string_lossy().into_owned());
        }
    }
    env
}

/// The variables the activation of `prefix` adds to `base`. The activation shell runs with exactly `base`, so the
/// result holds only the additions and changes.
fn activate(
    prefix: &Path,
    base: &HashMap<String, String>,
) -> Result<HashMap<String, String>, String> {
    let activator = Activator::from_path(prefix, Bash::default(), Subdir::Linux64)
        .map_err(|e| e.to_string())?;
    let variables = ActivationVariables {
        current_env: base.clone(),
        path_modification_behavior: PathModificationBehavior::Prepend,
        ..Default::default()
    };
    let shell_env: HashMap<&OsStr, &OsStr> = base
        .iter()
        .map(|(k, v)| (OsStr::new(k.as_str()), OsStr::new(v.as_str())))
        .collect();
    activator
        .run_activation(variables, Some(shell_env))
        .map_err(|e| e.to_string())
}

/// Removes an installed simulator and returns the bytes that went with it: the files of its environment whose every
/// link was inside it. Files it shares with the package cache stay until `gc` (or until nothing links to them).
/// Refused while a run or an install holds its lock.
pub fn uninstall(store: &Store, entry: &Simulator) -> Result<u64, SimError> {
    let _lock = SimLock::exclusive_nonblocking(store, &entry.id).map_err(|e| match e {
        LockError::Busy { id } => SimError::Busy {
            id,
            what: "in use by a run or an install; cancel it first (`cancel_simulation` for a run) or wait for it to \
                   end"
                .into(),
        },
        LockError::Io(e) => e,
    })?;
    if !store.env_dir(&entry.id).exists() {
        return Err(SimError::not_installed(&entry.id, entry.approx_size_mb));
    }
    let freed = uninstall_frees(store, &entry.id);
    remove_env(store, &entry.id)?;
    let _ = fs::remove_file(store.progress_path(&entry.id));
    Ok(freed)
}

/// The bytes that uninstalling `id` would free right now: the files of its environment whose every link is inside
/// it. Measured now, not from the receipt, because the cache may have changed since the install.
pub fn uninstall_frees(store: &Store, id: &str) -> u64 {
    tree_sizes(&store.env_dir(id)).1
}

/// Runs the smoke check again on an installed simulator and returns its output. A failure changes nothing on disk.
pub async fn verify(store: &Store, entry: &Simulator) -> Result<String, SimError> {
    let _lock = SimLock::shared_nonblocking(store, &entry.id).map_err(|e| match e {
        LockError::Busy { id } => SimError::Busy {
            id,
            what: "being installed or uninstalled; wait for that to finish before verifying".into(),
        },
        LockError::Io(e) => e,
    })?;
    match classify(store, entry) {
        Status::Installed { .. } | Status::Outdated { .. } => {
            run_check(&store.env_dir(&entry.id), entry).await
        }
        Status::NotInstalled => Err(SimError::not_installed(&entry.id, entry.approx_size_mb)),
        Status::Broken { reason } => Err(SimError::Broken {
            id: entry.id.clone(),
            reason,
        }),
        Status::Installing { .. } => Err(SimError::Busy {
            id: entry.id.clone(),
            what: "being installed; verify it once the install has finished".into(),
        }),
    }
}

/// Empties the package cache and the repodata cache. Installed environments are unaffected: their files are hardlinks
/// or copies that stay on disk. Refused while any install is running. Returns the bytes actually freed, which excludes
/// cache files that an installed environment still links to.
pub fn gc(store: &Store) -> Result<u64, SimError> {
    if let Ok(entries) = fs::read_dir(store.root().join("progress")) {
        for entry in entries.flatten() {
            let Some(id) = entry
                .path()
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
            else {
                continue;
            };
            if matches!(
                SimLock::shared_nonblocking(store, &id),
                Err(LockError::Busy { .. })
            ) {
                return Err(SimError::Busy {
                    id,
                    what: "being installed, so the cache cannot be cleaned yet; wait for the install to finish".into(),
                });
            }
        }
    }
    // A cache file that an installed simulator still links to keeps its bytes until that simulator is uninstalled.
    // Only the bytes whose every link is in the cache are freed, and those are what this returns.
    let mut doomed = Census::default();
    for dir in [store.pkgs_dir(), store.repodata_dir()] {
        doomed.add_tree(&dir);
    }
    let freed = doomed.exclusive_bytes();
    for dir in [store.pkgs_dir(), store.repodata_dir()] {
        if dir.exists() {
            fs::remove_dir_all(&dir).map_err(|e| SimError::io_at(&dir, e))?;
        }
    }
    store.ensure_dirs()?;
    Ok(freed)
}

/// The status of a simulator and the copy found on the system, if any. Reads files only: it never changes the store.
pub fn status(store: &Store, entry: &Simulator) -> SimStatus {
    let installing = store.progress_path(&entry.id).exists()
        && store.lock_path(&entry.id).exists()
        && matches!(
            SimLock::shared_nonblocking(store, &entry.id),
            Err(LockError::Busy { .. })
        );
    let status = if installing {
        Status::Installing {
            progress: read_progress(&store.progress_path(&entry.id)),
        }
    } else {
        classify(store, entry)
    };
    SimStatus {
        status,
        system_copy: find_system_copy(store, entry),
    }
}

/// The status from the files alone: environment, receipt and catalog version. Does not look at locks.
fn classify(store: &Store, entry: &Simulator) -> Status {
    if !store.env_dir(&entry.id).exists() {
        return Status::NotInstalled;
    }
    match Receipt::read(&store.receipt_path(&entry.id)) {
        Ok(None) => Status::Broken {
            reason: "the environment has no receipt, so its install was interrupted or failed"
                .into(),
        },
        Err(e) => Status::Broken {
            reason: format!("the receipt cannot be read ({e})"),
        },
        Ok(Some(receipt)) if receipt.id != entry.id => Status::Broken {
            reason: format!("the receipt belongs to `{}`", receipt.id),
        },
        Ok(Some(receipt))
            if receipt.catalog_version == entry.version && receipt.specs == entry.specs =>
        {
            Status::Installed {
                version: receipt.catalog_version,
                installed_at: receipt.installed_at,
                size_bytes: receipt.size_bytes,
            }
        }
        Ok(Some(receipt)) => Status::Outdated {
            installed_version: receipt.catalog_version,
            catalog_version: entry.version.clone(),
        },
    }
}

/// The first of the simulator's `system_programs` found on PATH, outside the store. Reported only, never used.
fn find_system_copy(store: &Store, entry: &Simulator) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for program in &entry.system_programs {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(program);
            if candidate.starts_with(store.root()) {
                continue;
            }
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Removes the environment folder. The lock is held by the caller.
fn remove_env(store: &Store, id: &str) -> Result<(), SimError> {
    let env = store.env_dir(id);
    if env.exists() {
        fs::remove_dir_all(&env).map_err(|e| SimError::io_at(&env, e))?;
    }
    let _ = fs::remove_file(store.progress_path(id));
    Ok(())
}

/// Fails unless `free_bytes` covers twice the simulator's approximate size, the margin the solver and the package
/// cache need on top of the installed files.
pub(crate) fn check_disk(free_bytes: u64, approx_size_mb: u64) -> Result<(), SimError> {
    let needed_mb = approx_size_mb.saturating_mul(2);
    let free_mb = free_bytes / MB;
    if free_mb < needed_mb {
        return Err(SimError::NotEnoughDisk { needed_mb, free_mb });
    }
    Ok(())
}

/// Free bytes available to this user on the filesystem holding `path`.
fn free_bytes(path: &Path) -> Result<u64, SimError> {
    use std::os::unix::ffi::OsStrExt;
    let c_path =
        std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| SimError::Data {
            what: format!("the path `{}`", path.display()),
            detail: "contains a NUL byte".into(),
        })?;
    // SAFETY: a zeroed statvfs is a valid output buffer, and the path is a valid NUL-terminated string.
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stats) };
    if rc != 0 {
        return Err(SimError::io_at(path, std::io::Error::last_os_error()));
    }
    Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_check_needs_twice_the_size() {
        // 500 MB needed for a 250 MB simulator.
        assert!(check_disk(500 * MB, 250).is_ok());
        let err = check_disk(499 * MB, 250).unwrap_err();
        assert!(matches!(
            err,
            SimError::NotEnoughDisk {
                needed_mb: 500,
                free_mb: 499
            }
        ));
    }

    #[test]
    fn disk_check_reports_the_numbers_it_used() {
        let message = check_disk(MB, 1200).unwrap_err().to_string();
        assert!(
            message.contains("2400 MB") && message.contains("1 MB"),
            "{message}"
        );
    }

    #[test]
    fn free_space_of_an_existing_folder_is_readable() {
        let dir = tempfile::tempdir().unwrap();
        assert!(free_bytes(dir.path()).unwrap() > 0);
    }

    #[test]
    fn activation_runs_the_environments_own_scripts() {
        // OpenFOAM and similar packages set their variables in etc/conda/activate.d; that must reach the run.
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path();
        let scripts = prefix.join("etc/conda/activate.d");
        fs::create_dir_all(&scripts).unwrap();
        fs::write(
            scripts.join("sim.sh"),
            "export PHYSICAL_SIM_TEST=from-activation\n",
        )
        .unwrap();
        let env = activate(prefix, &base_env()).expect("activation should succeed");
        assert_eq!(
            env.get("PHYSICAL_SIM_TEST").map(String::as_str),
            Some("from-activation")
        );
        assert_eq!(
            env.get("CONDA_PREFIX").map(String::as_str),
            Some(prefix.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn a_failed_activation_falls_back_to_the_base_environment_not_the_host() {
        // SAFETY: restored right after; no other test in this module reads this variable.
        unsafe { std::env::set_var("PHYSICAL_TEST_SECRET", "x") };
        let env = activated_env(Path::new("/nonexistent/physical-sims-prefix"));
        unsafe { std::env::remove_var("PHYSICAL_TEST_SECRET") };
        let env = env.unwrap();
        assert!(!env.contains_key("PHYSICAL_TEST_SECRET"), "{env:?}");
        assert!(
            env["PATH"].ends_with(BASE_PATH),
            "the fallback prepends the prefix to the base PATH: {}",
            env["PATH"]
        );
    }

    #[test]
    fn program_lookup_prefers_the_environment_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("tool"), "#!/bin/sh\n").unwrap();
        let mut env = HashMap::new();
        env.insert(
            "PATH".to_string(),
            format!("/nonexistent:{}", bin.display()),
        );
        assert_eq!(
            resolve_program("tool", &env),
            bin.join("tool").to_string_lossy()
        );
        assert_eq!(resolve_program("missing", &env), "missing");
        assert_eq!(resolve_program("/abs/tool", &env), "/abs/tool");
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;
    use crate::catalog::Catalog;
    use crate::store::{Phase, Progress, Receipt};

    fn fixture() -> (tempfile::TempDir, Store, Simulator) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sims"));
        store.ensure_dirs().unwrap();
        let entry = Catalog::builtin().unwrap().get("calculix").unwrap().clone();
        (dir, store, entry)
    }

    fn write_receipt(store: &Store, entry: &Simulator, catalog_version: &str, specs: Vec<String>) {
        let receipt = Receipt {
            id: entry.id.clone(),
            catalog_version: catalog_version.into(),
            specs,
            packages: Vec::new(),
            installed_at: "2026-12-08T10:00:00+00:00".into(),
            check_output: "CalculiX Version 2.24".into(),
            size_bytes: 1234,
            exclusive_bytes: 0,
        };
        receipt
            .write_atomic(&store.receipt_path(&entry.id))
            .unwrap();
    }

    fn fake_progress() -> Progress {
        Progress {
            phase: Phase::Downloading,
            packages_total: 3,
            packages_done: 1,
            bytes_total: 100,
            bytes_done: 40,
            started_at: "2026-12-08T10:00:00+00:00".into(),
            updated_at: "2026-12-08T10:00:05+00:00".into(),
            pid: 4242,
        }
    }

    #[test]
    fn no_environment_is_not_installed() {
        let (_dir, store, entry) = fixture();
        assert_eq!(status(&store, &entry).status, Status::NotInstalled);
    }

    #[test]
    fn environment_without_receipt_is_broken() {
        let (_dir, store, entry) = fixture();
        fs::create_dir_all(store.env_dir(&entry.id)).unwrap();
        assert!(matches!(
            status(&store, &entry).status,
            Status::Broken { .. }
        ));
    }

    #[test]
    fn unreadable_receipt_is_broken_with_the_reason() {
        let (_dir, store, entry) = fixture();
        fs::create_dir_all(store.env_dir(&entry.id)).unwrap();
        fs::write(store.receipt_path(&entry.id), "{oops").unwrap();
        let Status::Broken { reason } = status(&store, &entry).status else {
            panic!("expected broken");
        };
        assert!(reason.contains("cannot be read"), "{reason}");
    }

    #[test]
    fn matching_receipt_is_installed() {
        let (_dir, store, entry) = fixture();
        fs::create_dir_all(store.env_dir(&entry.id)).unwrap();
        write_receipt(&store, &entry, &entry.version, entry.specs.clone());
        match status(&store, &entry).status {
            Status::Installed {
                version,
                size_bytes,
                ..
            } => {
                assert_eq!(version, "2.24");
                assert_eq!(size_bytes, 1234);
            }
            other => panic!("expected installed, got {other:?}"),
        }
    }

    #[test]
    fn a_different_catalog_version_is_outdated() {
        let (_dir, store, entry) = fixture();
        fs::create_dir_all(store.env_dir(&entry.id)).unwrap();
        write_receipt(&store, &entry, "2.23", vec!["calculix ==2.23".into()]);
        assert_eq!(
            status(&store, &entry).status,
            Status::Outdated {
                installed_version: "2.23".into(),
                catalog_version: "2.24".into(),
            }
        );
    }

    #[test]
    fn changed_specs_with_the_same_version_are_outdated() {
        let (_dir, store, entry) = fixture();
        fs::create_dir_all(store.env_dir(&entry.id)).unwrap();
        write_receipt(
            &store,
            &entry,
            &entry.version,
            vec!["calculix ==2.24".into(), "numpy".into()],
        );
        assert!(matches!(
            status(&store, &entry).status,
            Status::Outdated { .. }
        ));
    }

    #[test]
    fn progress_file_with_a_held_exclusive_lock_is_installing() {
        let (_dir, store, entry) = fixture();
        let held = SimLock::exclusive_nonblocking(&store, &entry.id).unwrap();
        write_atomic(
            &store.progress_path(&entry.id),
            &serde_json::to_vec(&fake_progress()).unwrap(),
        )
        .unwrap();
        let found = status(&store, &entry);
        assert_eq!(
            found.status,
            Status::Installing {
                progress: Some(fake_progress())
            }
        );
        drop(held);
        // Once the installer is gone the same file means nothing: the lock is free and there is no environment.
        assert_eq!(status(&store, &entry).status, Status::NotInstalled);
    }

    #[test]
    fn progress_file_without_a_lock_is_stale_not_installing() {
        let (_dir, store, entry) = fixture();
        write_atomic(
            &store.progress_path(&entry.id),
            &serde_json::to_vec(&fake_progress()).unwrap(),
        )
        .unwrap();
        assert_eq!(status(&store, &entry).status, Status::NotInstalled);
    }

    #[test]
    fn system_copy_is_reported_and_store_copies_are_skipped() {
        let (dir, store, mut entry) = fixture();
        let bin = dir.path().join("sysbin");
        fs::create_dir_all(&bin).unwrap();
        let tool = bin.join("fake-ccx");
        fs::write(&tool, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        entry.system_programs = vec!["fake-ccx".into()];
        let old_path = std::env::var_os("PATH");
        let new_path =
            std::env::join_paths([store.env_dir(&entry.id).join("bin"), bin.clone()]).unwrap();
        // SAFETY: tests in this module do not read PATH concurrently; restored below.
        unsafe { std::env::set_var("PATH", &new_path) };
        let found = status(&store, &entry).system_copy;
        match old_path {
            Some(p) => unsafe { std::env::set_var("PATH", p) },
            None => unsafe { std::env::remove_var("PATH") },
        }
        assert_eq!(found, Some(tool));
    }

    #[test]
    fn uninstall_is_refused_while_a_shared_lock_is_held() {
        let (_dir, store, entry) = fixture();
        fs::create_dir_all(store.env_dir(&entry.id)).unwrap();
        let run_lock = SimLock::shared_nonblocking(&store, &entry.id).unwrap();
        let err = uninstall(&store, &entry).unwrap_err();
        assert!(matches!(err, SimError::Busy { .. }), "{err:?}");
        assert!(err.to_string().contains("cancel it first"), "{err}");
        assert!(
            store.env_dir(&entry.id).exists(),
            "nothing may be removed while in use"
        );
        drop(run_lock);
        uninstall(&store, &entry).unwrap();
        assert!(!store.env_dir(&entry.id).exists());
    }

    #[test]
    fn uninstalling_what_is_not_installed_says_how_to_install_it() {
        let (_dir, store, entry) = fixture();
        let err = uninstall(&store, &entry).unwrap_err();
        assert!(err.to_string().contains("install_simulator"), "{err}");
    }

    #[test]
    fn gc_refuses_while_an_install_holds_its_lock() {
        let (_dir, store, entry) = fixture();
        let held = SimLock::exclusive_nonblocking(&store, &entry.id).unwrap();
        write_atomic(
            &store.progress_path(&entry.id),
            &serde_json::to_vec(&fake_progress()).unwrap(),
        )
        .unwrap();
        assert!(matches!(gc(&store), Err(SimError::Busy { .. })));
        drop(held);
        let result = gc(&store);
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn gc_empties_the_cache_and_reports_the_bytes() {
        let (_dir, store, _entry) = fixture();
        fs::write(store.pkgs_dir().join("x.conda"), vec![0u8; 4096]).unwrap();
        let freed = gc(&store).unwrap();
        assert!(freed >= 4096);
        assert_eq!(fs::read_dir(store.pkgs_dir()).unwrap().count(), 0);
        assert!(store.pkgs_dir().exists());
    }

    #[test]
    fn check_failure_message_keeps_the_last_lines() {
        let text: String = (1..=30).map(|i| format!("line {i}\n")).collect();
        let tail = tail_lines(&text, CHECK_TAIL_LINES);
        assert!(tail.starts_with("line 11"));
        assert!(tail.ends_with("line 30"));
    }
}

#[cfg(test)]
mod gc_tests {
    use super::*;

    #[test]
    fn gc_reports_only_the_cache_bytes_no_environment_still_links_to() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sims"));
        store.ensure_dirs().unwrap();
        let cached = store.pkgs_dir().join("shared.so");
        fs::write(&cached, vec![0u8; 3000]).unwrap();
        fs::write(store.pkgs_dir().join("loose.txt"), vec![0u8; 500]).unwrap();
        let env = store.env_dir("calculix");
        fs::create_dir_all(&env).unwrap();
        fs::hard_link(&cached, env.join("shared.so")).unwrap();

        let freed = gc(&store).unwrap();
        assert_eq!(
            freed, 500,
            "the hardlinked file stays on disk until the environment goes"
        );
        assert!(
            env.join("shared.so").exists(),
            "the environment keeps its file"
        );
    }

    #[test]
    fn last_install_round_trips_and_is_absent_before_any_install() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sims"));
        store.ensure_dirs().unwrap();
        assert_eq!(last_install(&store, "calculix"), None);
        let record = LastInstall {
            started_at: "2026-12-08T10:00:00+00:00".into(),
            ended_at: "2026-12-08T10:02:00+00:00".into(),
            outcome: InstallOutcome::Failed,
            error: Some("boom".into()),
            pid: 7,
        };
        write_last_install(&store, "calculix", &record).unwrap();
        assert_eq!(last_install(&store, "calculix"), Some(record));
    }
}
