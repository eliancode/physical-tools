//! `physical-server sim`: the simulation manager from the command line. It calls the same functions as the MCP tools,
//! so the CLI and the agents share one store. Every subcommand prints for a person and returns whether it succeeded,
//! which becomes the exit code. Errors print the `SimError` text, which says what to do next.
//!
//! Runs started here have no roots fence: the person runs the command, so the working folder is theirs to choose.

use crate::config;
use clap::{Args, Subcommand};
use physical_sims::{
    Catalog, DEFAULT_TIMEOUT, DiskUsage, FileChange, FileKind, InstallOpts, InstallOutcome,
    LastInstall, LogPaths, Phase, Progress, Purpose, Receipt, RunManager, RunRecord, RunRequest,
    RunState, RunView, SimError, SimStatus, Simulator, Status, Store, disk_usage, last_install,
};
use serde::Serialize;
use std::fs::File;
use std::io::{BufRead, BufReader, IsTerminal, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

const MB: f64 = 1024.0 * 1024.0;
const GB: f64 = 1024.0 * MB;

/// Time limit of `sim run` when `--timeout` is not given, in seconds. The same as the library's default.
const DEFAULT_TIMEOUT_SECS: u64 = DEFAULT_TIMEOUT.as_secs();

/// How often `sim run` looks at the run and copies new log lines to the terminal.
const FOLLOW_EVERY: Duration = Duration::from_millis(200);

/// Changed files printed after a run; the rest are counted.
const FILES_PRINTED: usize = 20;

/// Log lines printed by `sim status`, per log.
const STATUS_LINES: usize = 10;

/// Runs printed by `sim runs` without `--all`.
const RUNS_PRINTED: usize = 20;

#[derive(Args)]
pub struct ConfigArg {
    /// Config file. Defaults to $PHYSICAL_CONFIG, then ~/.config/physical-tools/server.toml.
    #[arg(long)]
    pub config: Option<PathBuf>,
}

#[derive(Subcommand)]
pub enum SimCommand {
    /// List the simulators with their status. Installed ones show their size on disk.
    List {
        #[command(flatten)]
        cfg: ConfigArg,
        /// Only simulators whose domains include this one, for example `fea`.
        #[arg(long)]
        domain: Option<String>,
        /// Only simulators with an environment on disk (installed, outdated or broken).
        #[arg(long)]
        installed: bool,
        /// Print JSON instead of the table.
        #[arg(long)]
        json: bool,
    },
    /// Show everything the catalog says about one simulator, with its status, receipt and last install.
    Info {
        id: String,
        #[command(flatten)]
        cfg: ConfigArg,
        #[arg(long)]
        json: bool,
    },
    /// Install simulators from conda-forge. Asks before each one unless `--yes` is set.
    Install {
        #[arg(required = true)]
        ids: Vec<String>,
        /// Reinstall simulators that are already installed.
        #[arg(long)]
        force: bool,
        /// Do not ask. Required when stdin is not a terminal.
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        cfg: ConfigArg,
    },
    /// Remove installed simulators. Asks unless `--yes` is set.
    Uninstall {
        #[arg(required = true)]
        ids: Vec<String>,
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        cfg: ConfigArg,
    },
    /// Run the smoke check of an installed simulator again.
    Verify {
        id: String,
        #[command(flatten)]
        cfg: ConfigArg,
    },
    /// Run a program of an installed simulator in a folder and follow its output until it ends. Ctrl-C cancels it.
    /// Options go before the program; everything after the program is passed to it, so `-parallel` works.
    Run {
        /// Simulator id, for example `calculix`.
        id: String,
        /// A program of the simulator, for example `ccx`.
        program: String,
        /// Arguments for the program.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
        /// Working folder. Defaults to the current folder.
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Time limit in seconds (at most 86400). The run is stopped when it is reached.
        #[arg(long, default_value_t = DEFAULT_TIMEOUT_SECS)]
        timeout: u64,
        /// What the run should find out (at most 200 characters). Every run says why it exists.
        #[arg(long)]
        question: String,
        /// What changes depending on the answer (at most 200 characters).
        #[arg(long)]
        decision: String,
        /// Load, fixation and material values the model uses (at most 400 characters).
        #[arg(long)]
        assumptions: String,
        /// Start the run and return at once. `sim status <run_id>` shows its result later.
        #[arg(long)]
        detach: bool,
        /// Internal: the background process of a detached run. Not for people.
        #[arg(long, hide = true)]
        supervise: bool,
        #[command(flatten)]
        cfg: ConfigArg,
    },
    /// List recent runs, newest first.
    Runs {
        /// Every run, not just the most recent 20.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        cfg: ConfigArg,
    },
    /// Show one run: its state, the files it changed, the last lines of its logs and where the logs are.
    #[command(name = "status")]
    RunStatus {
        run_id: String,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        cfg: ConfigArg,
    },
    /// Stop a running run. It gets SIGTERM, then SIGKILL after 10 s.
    Cancel {
        run_id: String,
        #[command(flatten)]
        cfg: ConfigArg,
    },
    /// Empty the package cache and the repodata cache. Installed simulators are not affected.
    Gc {
        #[command(flatten)]
        cfg: ConfigArg,
    },
    /// Read a result file as the simulation card would and say what it holds: steps, fields with their ranges, the
    /// surfaces and lines, bodies, particles, plots. Reads .vtu .vtp .vtk .pvd .series .frd, the JSON result
    /// format and .csv.
    Result {
        path: PathBuf,
        /// A field to read, as `array` or `array:component` (component: magnitude, von_mises, max_principal,
        /// min_principal or an index). Repeat for more. Omitted: chosen from the file.
        #[arg(long)]
        field: Vec<String>,
        #[arg(long)]
        json: bool,
    },
}

/// Runs one `sim` subcommand. `true` on success; a failure has already been printed.
pub async fn run(command: SimCommand) -> bool {
    // A person who pipes into `head` closes the pipe early. That is a normal end: with the default action the process
    // ends quietly instead of panicking on a failed write. Only the `sim` commands reset it; the server keeps Rust's
    // default.
    // SAFETY: setting a signal's disposition to SIG_DFL touches no memory of ours.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };

    let result = match command {
        SimCommand::List {
            cfg,
            domain,
            installed,
            json,
        } => open(cfg.config.as_deref())
            .and_then(|sims| list(&sims, domain.as_deref(), installed, json)),
        SimCommand::Info { id, cfg, json } => {
            open(cfg.config.as_deref()).and_then(|sims| info(&sims, &id, json))
        }
        SimCommand::Install {
            ids,
            force,
            yes,
            cfg,
        } => match open(cfg.config.as_deref()) {
            Ok(sims) => install_all(&sims, &ids, force, yes).await,
            Err(e) => Err(e),
        },
        SimCommand::Uninstall { ids, yes, cfg } => match open(cfg.config.as_deref()) {
            Ok(sims) => uninstall_all(&sims, &ids, yes),
            Err(e) => Err(e),
        },
        SimCommand::Verify { id, cfg } => match open(cfg.config.as_deref()) {
            Ok(sims) => verify(&sims, &id).await,
            Err(e) => Err(e),
        },
        SimCommand::Run {
            id,
            program,
            args,
            cwd,
            timeout,
            question,
            decision,
            assumptions,
            detach,
            supervise,
            cfg,
        } => match open(cfg.config.as_deref()) {
            Ok(sims) => {
                let opts = RunOpts {
                    id,
                    program,
                    args,
                    cwd,
                    timeout,
                    purpose: Purpose {
                        question,
                        decision,
                        assumptions,
                    },
                    detach,
                    supervise,
                };
                run_program(&sims, opts).await
            }
            Err(e) => Err(e),
        },
        SimCommand::Runs { all, json, cfg } => {
            open(cfg.config.as_deref()).and_then(|sims| runs(&sims, all, json))
        }
        SimCommand::RunStatus { run_id, json, cfg } => {
            open(cfg.config.as_deref()).and_then(|sims| run_status(&sims, &run_id, json))
        }
        SimCommand::Cancel { run_id, cfg } => match open(cfg.config.as_deref()) {
            Ok(sims) => cancel_run(&sims, &run_id).await,
            Err(e) => Err(e),
        },
        SimCommand::Gc { cfg } => open(cfg.config.as_deref()).and_then(|sims| gc(&sims.store)),
        SimCommand::Result { path, field, json } => show_result(path, &field, json),
    };
    match result {
        Ok(ok) => ok,
        Err(e) => {
            eprintln!("{e:#}");
            false
        }
    }
}

/// What the `sim` commands work on: the catalog, the store and the run limit of the config.
struct Sims {
    catalog: Catalog,
    store: Store,
    max_parallel: usize,
    /// The config file in use, passed on to a detached run's background process.
    config_path: PathBuf,
}

impl Sims {
    fn manager(&self) -> RunManager {
        RunManager::new(self.store.clone(), self.catalog.clone(), self.max_parallel)
    }
}

/// The catalog and the store of the config. The store directory is not created here.
fn open(config_path: Option<&Path>) -> anyhow::Result<Sims> {
    let loaded = config::load(config_path)?;
    Ok(Sims {
        catalog: Catalog::builtin()?,
        store: Store::new(loaded.config.sims_dir()),
        max_parallel: loaded.config.sims.max_parallel_runs,
        config_path: loaded.path,
    })
}

fn list(
    sims: &Sims,
    domain: Option<&str>,
    installed_only: bool,
    json: bool,
) -> anyhow::Result<bool> {
    let store = &sims.store;
    let mut rows = Vec::new();
    for entry in sims.catalog.all() {
        if domain.is_some_and(|d| !entry.domains.iter().any(|x| x == d)) {
            continue;
        }
        let state = physical_sims::status(store, entry);
        if installed_only && matches!(state.status, Status::NotInstalled) {
            continue;
        }
        rows.push(ListRow {
            simulator: entry,
            size_bytes: installed_size(store, &entry.id),
            state,
        });
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(true);
    }
    if rows.is_empty() {
        println!("No simulator matches. `physical-server sim list` shows all of them.");
    } else {
        let table: Vec<Vec<String>> = rows
            .iter()
            .map(|r| {
                vec![
                    r.simulator.id.clone(),
                    r.simulator.name.clone(),
                    r.simulator.version.clone(),
                    r.simulator.domains.join(","),
                    status_cell(&r.state),
                    size_cell(r.size_bytes, r.simulator.approx_size_mb),
                    gpu_name(r.simulator),
                ]
            })
            .collect();
        print_table(
            &["ID", "NAME", "VERSION", "DOMAINS", "STATUS", "SIZE", "GPU"],
            &table,
        );
    }
    println!("{}", store_footer(&disk_usage(store)));
    Ok(true)
}

/// The line under `sim list`: what the whole store takes on disk, with shared files counted once.
fn store_footer(usage: &DiskUsage) -> String {
    format!(
        "store: {} on disk (envs + cache, shared files counted once)",
        format_size(usage.total_unique_bytes)
    )
}

/// One row of `sim list`. The JSON uses the same catalog and status types as the library.
#[derive(Serialize)]
struct ListRow<'a> {
    #[serde(flatten)]
    simulator: &'a Simulator,
    size_bytes: Option<u64>,
    state: SimStatus,
}

fn info(sims: &Sims, id: &str, json: bool) -> anyhow::Result<bool> {
    let store = &sims.store;
    let entry = sims.catalog.require(id)?;
    let state = physical_sims::status(store, entry);
    let receipt = Receipt::read(&store.receipt_path(id))?;
    let last = last_install(store, id);
    let env = store.env_dir(id);
    if json {
        let out = InfoJson {
            simulator: entry,
            state: &state,
            receipt: receipt.as_ref().map(ReceiptSummary::from),
            last_install: last,
            env_path: &env,
        };
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(true);
    }
    let field = |key: &str, value: String| println!("{key:<13}{value}");
    field("id", entry.id.clone());
    field("name", entry.name.clone());
    field("version", entry.version.clone());
    field("summary", entry.summary.clone());
    field("domains", entry.domains.join(", "));
    field("homepage", entry.homepage.clone());
    field("license", entry.license.clone());
    field("gpu", gpu_name(entry));
    field(
        "approx size",
        format!(
            "~{} MB before install (download and new files, worst case)",
            entry.approx_size_mb
        ),
    );
    field("platforms", entry.platforms.join(", "));
    field("channels", entry.channels.join(", "));
    field("specs", entry.specs.join(", "));
    field("programs", entry.programs.join(", "));
    field(
        "system copy",
        state
            .system_copy
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "none on PATH".into()),
    );
    field("status", status_cell(&state));
    match &receipt {
        Some(r) => {
            field("installed", r.installed_at.clone());
            // Measured now: the receipt's figure is from the install, and a `gc` since then changes it.
            field(
                "size",
                format!(
                    "{} on disk, of which {} is only in this simulator",
                    format_bytes(r.size_bytes),
                    format_bytes(physical_sims::uninstall_frees(store, id))
                ),
            );
            field("packages", r.packages.len().to_string());
        }
        None => field("receipt", "none".into()),
    }
    field(
        "last install",
        match &last {
            Some(l) => last_install_line(l),
            None => "none recorded".into(),
        },
    );
    field("env", env.display().to_string());
    field(
        "check",
        format!(
            "{} {} (must print \"{}\")",
            entry.check.program,
            entry.check.args.join(" "),
            entry.check.expect
        ),
    );
    println!("usage");
    for line in entry.usage.notes.trim().lines() {
        println!("  {line}");
    }
    Ok(true)
}

/// `failed 2026-12-08 10:02: <error>`, or `installed 2026-12-08 10:02`.
fn last_install_line(last: &LastInstall) -> String {
    let when = last
        .ended_at
        .get(..16)
        .unwrap_or(&last.ended_at)
        .replace('T', " ");
    match (&last.outcome, &last.error) {
        (InstallOutcome::Failed, Some(error)) => format!("failed {when}: {error}"),
        (InstallOutcome::Failed, None) => format!("failed {when}"),
        (InstallOutcome::Installed, _) => format!("installed {when}"),
    }
}

#[derive(Serialize)]
struct ReceiptSummary {
    installed_at: String,
    size_bytes: u64,
    exclusive_bytes: u64,
    packages: usize,
    catalog_version: String,
}

impl From<&Receipt> for ReceiptSummary {
    fn from(r: &Receipt) -> Self {
        Self {
            installed_at: r.installed_at.clone(),
            size_bytes: r.size_bytes,
            exclusive_bytes: r.exclusive_bytes,
            packages: r.packages.len(),
            catalog_version: r.catalog_version.clone(),
        }
    }
}

#[derive(Serialize)]
struct InfoJson<'a> {
    #[serde(flatten)]
    simulator: &'a Simulator,
    state: &'a SimStatus,
    receipt: Option<ReceiptSummary>,
    last_install: Option<LastInstall>,
    env_path: &'a Path,
}

async fn install_all(sims: &Sims, ids: &[String], force: bool, yes: bool) -> anyhow::Result<bool> {
    require_terminal_or_yes(yes)?;
    let mut all_ok = true;
    for id in ids {
        if let Err(e) = install_one(sims, id, force, yes).await {
            eprintln!("{e:#}");
            all_ok = false;
        }
    }
    Ok(all_ok)
}

async fn install_one(sims: &Sims, id: &str, force: bool, yes: bool) -> anyhow::Result<()> {
    let store = &sims.store;
    let entry = sims.catalog.require(id)?;
    let state = physical_sims::status(store, entry);
    if matches!(state.status, Status::Installed { .. }) && !force {
        return Err(SimError::AlreadyInstalled { id: id.into() }.into());
    }
    println!(
        "{} {} ({}): about {} MB to install",
        entry.name, entry.version, entry.id, entry.approx_size_mb
    );
    println!(
        "free disk space: {} on {}",
        free_space(store.root())
            .map(format_mb)
            .unwrap_or_else(|| "unknown".into()),
        store.root().display()
    );
    if !confirm("Install?", yes)? {
        println!("skipped {id}");
        return Ok(());
    }
    let started = Instant::now();
    let result = physical_sims::install(store, entry, InstallOpts { force }, print_progress).await;
    println!();
    let receipt = match result {
        Ok(receipt) => receipt,
        Err(e) => {
            return Err(anyhow::anyhow!(
                "{e}\nThe outcome is kept: `physical-server sim info {id}` shows the last install."
            ));
        }
    };
    println!(
        "installed {id} {} in {}: {} on disk, {} packages",
        entry.version,
        format_duration(started.elapsed()),
        format_mb(receipt.size_bytes),
        receipt.packages.len()
    );
    Ok(())
}

/// One updating line: the phase, packages done of total, and megabytes done of total.
fn print_progress(p: &Progress) {
    let line = format!(
        "  {:<11} {}/{} packages  {:.1}/{:.1} MB",
        phase_name(p.phase),
        p.packages_done,
        p.packages_total,
        p.bytes_done as f64 / MB,
        p.bytes_total as f64 / MB,
    );
    print!("\r{line:<79}");
    let _ = std::io::stdout().flush();
}

fn uninstall_all(sims: &Sims, ids: &[String], yes: bool) -> anyhow::Result<bool> {
    require_terminal_or_yes(yes)?;
    let mut all_ok = true;
    for id in ids {
        let outcome = (|| -> anyhow::Result<()> {
            let entry = sims.catalog.require(id)?;
            let would_free = physical_sims::uninstall_frees(&sims.store, id);
            if !confirm(
                &format!(
                    "Uninstall {} {}? It frees {}. Files it shares with the package cache stay until `sim gc`.",
                    entry.name,
                    entry.version,
                    format_bytes(would_free)
                ),
                yes,
            )? {
                println!("skipped {id}");
                return Ok(());
            }
            let freed = physical_sims::uninstall(&sims.store, entry)?;
            println!("uninstalled {id}, freed {}", format_bytes(freed));
            Ok(())
        })();
        if let Err(e) = outcome {
            eprintln!("{e:#}");
            all_ok = false;
        }
    }
    Ok(all_ok)
}

async fn verify(sims: &Sims, id: &str) -> anyhow::Result<bool> {
    let entry = sims.catalog.require(id)?;
    let output = physical_sims::verify(&sims.store, entry).await?;
    println!("{id}: smoke check passed");
    for line in output.trim().lines() {
        println!("  {line}");
    }
    Ok(true)
}

/// A request to run a program, as the command line gave it.
struct RunOpts {
    id: String,
    program: String,
    args: Vec<String>,
    cwd: Option<PathBuf>,
    timeout: u64,
    purpose: Purpose,
    detach: bool,
    /// This process is the background supervisor of a detached run.
    supervise: bool,
}

async fn run_program(sims: &Sims, opts: RunOpts) -> anyhow::Result<bool> {
    let cwd = match &opts.cwd {
        Some(dir) => std::path::absolute(dir)?,
        None => std::env::current_dir()?,
    };
    if opts.detach && !opts.supervise {
        return detach(sims, &opts, &cwd);
    }
    let manager = sims.manager();
    let record = manager
        .start(RunRequest {
            simulator: opts.id.clone(),
            program: opts.program.clone(),
            args: opts.args.clone(),
            cwd,
            timeout: Duration::from_secs(opts.timeout),
            purpose: opts.purpose.clone(),
        })
        .await?;
    let dir = sims.store.runs_dir().join(&record.id);
    println!("run {} started (logs: {})", record.id, dir.display());
    std::io::stdout().flush()?;

    if opts.supervise {
        // The detached run's supervisor: no output goes to the person any more, the record is the result.
        silence_stdio();
        let view = wait_until_done(&manager, &record.id).await?;
        return Ok(view.record.state == RunState::Succeeded);
    }

    let view = follow(&manager, &record.id, &view_logs(&dir)).await?;
    print_result(&view);
    Ok(view.record.state == RunState::Succeeded)
}

fn view_logs(dir: &Path) -> LogPaths {
    LogPaths {
        stdout: dir.join("stdout.log"),
        stderr: dir.join("stderr.log"),
    }
}

/// Starts the run in a background process of its own, which supervises it until it ends and writes its result. This
/// process returns once the background one has started the run and printed its id.
fn detach(sims: &Sims, opts: &RunOpts, cwd: &Path) -> anyhow::Result<bool> {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command
        .args([
            "sim",
            "run",
            &opts.id,
            &opts.program,
            "--supervise",
            "--cwd",
        ])
        .arg(cwd)
        .arg("--timeout")
        .arg(opts.timeout.to_string())
        .arg("--question")
        .arg(&opts.purpose.question)
        .arg("--decision")
        .arg(&opts.purpose.decision)
        .arg("--assumptions")
        .arg(&opts.purpose.assumptions)
        .arg("--config")
        .arg(&sims.config_path)
        .arg("--")
        .args(&opts.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own process group: a Ctrl-C in this terminal does not reach the run.
        .process_group(0);
    let mut child = command.spawn()?;
    let mut line = String::new();
    BufReader::new(child.stdout.take().expect("stdout is piped")).read_line(&mut line)?;
    if line.starts_with("run ") {
        print!("{line}");
        std::io::stdout().flush()?;
        return Ok(true);
    }
    let mut error = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        stderr.read_to_string(&mut error)?;
    }
    let _ = child.wait();
    if error.is_empty() {
        error = "the run did not start".into();
    }
    eprint!("{error}");
    Ok(false)
}

/// Points stdout and stderr at /dev/null, so a detached run keeps no pipe to the command that started it.
fn silence_stdio() {
    if let Ok(null) = File::options().write(true).open("/dev/null") {
        // SAFETY: dup2 on the process's own standard descriptors; it touches no memory of ours.
        unsafe {
            libc::dup2(null.as_raw_fd(), libc::STDOUT_FILENO);
            libc::dup2(null.as_raw_fd(), libc::STDERR_FILENO);
        }
    }
}

async fn wait_until_done(manager: &RunManager, id: &str) -> anyhow::Result<RunView> {
    loop {
        let view = manager.wait(id, Duration::from_secs(3600)).await?;
        if view.record.state != RunState::Running {
            return Ok(view);
        }
    }
}

/// Copies new log lines to the terminal until the run ends. Ctrl-C cancels the run instead, and the result is the
/// cancelled run.
async fn follow(manager: &RunManager, id: &str, logs: &LogPaths) -> anyhow::Result<RunView> {
    let mut stdout = LogCursor::new(logs.stdout.clone());
    let mut stderr = LogCursor::new(logs.stderr.clone());
    let mut interrupt = Box::pin(tokio::signal::ctrl_c());
    let view = loop {
        tokio::select! {
            view = manager.wait(id, FOLLOW_EVERY) => {
                let view = view?;
                stdout.copy_to(&mut std::io::stdout())?;
                stderr.copy_to(&mut std::io::stderr())?;
                if view.record.state != RunState::Running {
                    break view;
                }
            }
            _ = &mut interrupt => {
                eprintln!("Ctrl-C: cancelling run {id}");
                break manager.cancel(id).await?;
            }
        }
    };
    stdout.copy_to(&mut std::io::stdout())?;
    stderr.copy_to(&mut std::io::stderr())?;
    Ok(view)
}

/// A log file read from a byte offset: each call copies what was written since the last one.
struct LogCursor {
    path: PathBuf,
    offset: u64,
}

impl LogCursor {
    fn new(path: PathBuf) -> Self {
        Self { path, offset: 0 }
    }

    fn copy_to(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        let Ok(mut file) = File::open(&self.path) else {
            return Ok(());
        };
        file.seek(SeekFrom::Start(self.offset))?;
        self.offset += std::io::copy(&mut file, out)?;
        out.flush()
    }
}

/// The result of a run, after it has ended: state, exit, duration and the files it changed.
fn print_result(view: &RunView) {
    let r = &view.record;
    println!();
    println!("run {} {}", r.id, state_text(r));
    println!("duration  {}", format_secs(r.duration_s));
    print_files(&r.files_changed, r.files_changed_truncated);
}

fn print_files(files: &[FileChange], truncated: bool) {
    if files.is_empty() {
        println!("files changed  none");
        return;
    }
    let note = if truncated {
        " (the record keeps the first 200)"
    } else {
        ""
    };
    println!("files changed  {}{note}", files.len());
    for change in files.iter().take(FILES_PRINTED) {
        println!(
            "  {:<9} {}  ({})",
            kind_name(change.kind),
            change.path.display(),
            format_bytes(change.size_bytes)
        );
    }
    if files.len() > FILES_PRINTED {
        println!("  … and {} more", files.len() - FILES_PRINTED);
    }
}

fn runs(sims: &Sims, all: bool, json: bool) -> anyhow::Result<bool> {
    let limit = if all { usize::MAX } else { RUNS_PRINTED };
    let records = sims.manager().list(limit)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&records)?);
        return Ok(true);
    }
    if records.is_empty() {
        println!("No run yet. Start one with `physical-server sim run <id> <program>`.");
        return Ok(true);
    }
    let rows: Vec<Vec<String>> = records
        .iter()
        .map(|r| {
            vec![
                r.id.clone(),
                r.simulator.clone(),
                r.program.clone(),
                r.state.as_str().to_string(),
                r.started_at
                    .get(..19)
                    .unwrap_or(&r.started_at)
                    .replace('T', " "),
                match r.duration_s {
                    Some(s) => format_secs(Some(s)),
                    None => "running".into(),
                },
                r.cwd.display().to_string(),
            ]
        })
        .collect();
    print_table(
        &[
            "ID",
            "SIMULATOR",
            "PROGRAM",
            "STATE",
            "STARTED",
            "DURATION",
            "CWD",
        ],
        &rows,
    );
    Ok(true)
}

fn run_status(sims: &Sims, id: &str, json: bool) -> anyhow::Result<bool> {
    let view = sims.manager().get(id)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&view)?);
        return Ok(true);
    }
    let r = &view.record;
    let field = |key: &str, value: String| println!("{key:<11}{value}");
    field("run", r.id.clone());
    let args = if r.args.is_empty() {
        String::new()
    } else {
        format!(" {}", r.args.join(" "))
    };
    field(
        "simulator",
        format!(
            "{} {} {}{args}",
            r.simulator, r.simulator_version, r.program
        ),
    );
    field("state", state_text(r));
    field("started", r.started_at.clone());
    field(
        "ended",
        r.ended_at.clone().unwrap_or_else(|| "still running".into()),
    );
    field("duration", format_secs(r.duration_s));
    field("cwd", r.cwd.display().to_string());
    if let Some(p) = &r.purpose {
        field("question", p.question.clone());
        field("decision", p.decision.clone());
        field("assumes", p.assumptions.clone());
    }
    if let Some(warning) = &r.warning {
        field("warning", warning.clone());
    }
    field("stdout log", view.log_paths.stdout.display().to_string());
    field("stderr log", view.log_paths.stderr.display().to_string());
    print_files(&r.files_changed, r.files_changed_truncated);
    print_tail("last stdout", &view.stdout_tail);
    print_tail("last stderr", &view.stderr_tail);
    Ok(true)
}

fn print_tail(title: &str, lines: &[String]) {
    if lines.is_empty() {
        println!("{title}: nothing");
        return;
    }
    let shown = lines.len().min(STATUS_LINES);
    println!("{title} ({shown} lines):");
    for line in &lines[lines.len() - shown..] {
        println!("  {line}");
    }
}

async fn cancel_run(sims: &Sims, id: &str) -> anyhow::Result<bool> {
    let view = sims.manager().cancel(id).await?;
    println!("run {} {}", view.record.id, state_text(&view.record));
    Ok(view.record.state == RunState::Cancelled)
}

/// Empties the caches and says how much was freed. Only what no installed simulator still uses counts as freed.
fn gc(store: &Store) -> anyhow::Result<bool> {
    let freed = physical_sims::gc(store)?;
    println!(
        "freed {} from the package cache (cache files an installed simulator still uses stay until it is uninstalled)",
        format_size(freed)
    );
    Ok(true)
}

/// A non-interactive run must say so: asking would block or read nothing, so it refuses up front.
fn require_terminal_or_yes(yes: bool) -> anyhow::Result<()> {
    if yes || std::io::stdin().is_terminal() {
        return Ok(());
    }
    anyhow::bail!(
        "stdin is not a terminal, so the question cannot be asked. Pass --yes to go ahead without asking."
    )
}

/// Asks `question [y/N]` on stdin. `yes` skips the question. Only `y` or `yes` confirm.
fn confirm(question: &str, yes: bool) -> anyhow::Result<bool> {
    if yes {
        return Ok(true);
    }
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// Free bytes on the filesystem holding `path`, or of its nearest existing parent (the store may not exist yet).
fn free_space(path: &Path) -> Option<u64> {
    let existing = path
        .ancestors()
        .find(|p| p.exists())
        .unwrap_or_else(|| Path::new("/"));
    physical_api::disk_free_bytes(existing)
}

/// Unique and exclusive bytes of an installed simulator, from its receipt. `None` when there is no receipt.
fn installed_sizes(store: &Store, id: &str) -> Option<(u64, u64)> {
    Receipt::read(&store.receipt_path(id))
        .ok()
        .flatten()
        .map(|r| (r.size_bytes, r.exclusive_bytes))
}

/// Size of an installed simulator, from its receipt. `None` when there is no receipt.
fn installed_size(store: &Store, id: &str) -> Option<u64> {
    installed_sizes(store, id).map(|(size, _)| size)
}

fn status_cell(state: &SimStatus) -> String {
    let label = match &state.status {
        Status::NotInstalled => "not_installed",
        Status::Installing { .. } => "installing",
        Status::Installed { .. } => "installed",
        Status::Outdated { .. } => "outdated",
        Status::Broken { .. } => "broken",
    };
    match &state.system_copy {
        Some(path) => format!("{label} (system copy: {})", path.display()),
        None => label.to_string(),
    }
}

/// The installed size when there is one, else the catalog's estimate.
fn size_cell(installed: Option<u64>, approx_mb: u64) -> String {
    match installed {
        Some(bytes) => format_mb(bytes),
        None => format!("~{approx_mb} MB"),
    }
}

fn gpu_name(entry: &Simulator) -> String {
    match serde_json::to_value(entry.gpu) {
        Ok(serde_json::Value::String(s)) => s,
        _ => "?".into(),
    }
}

fn phase_name(phase: Phase) -> &'static str {
    match phase {
        Phase::Resolving => "resolving",
        Phase::Downloading => "downloading",
        Phase::Linking => "linking",
        Phase::Pypi => "installing PyPI packages",
        Phase::Building => "building from source",
        Phase::Checking => "checking",
    }
}

fn kind_name(kind: FileKind) -> &'static str {
    match kind {
        FileKind::Created => "created",
        FileKind::Modified => "modified",
    }
}

/// A run's state with what ended it: `succeeded (exit code 0)`, `failed (signal 9)`, `running`.
fn state_text(r: &RunRecord) -> String {
    match r.state {
        RunState::Running => "running".into(),
        RunState::Succeeded | RunState::Failed => match (r.exit_code, r.signal) {
            (Some(code), _) => format!("{} (exit code {code})", r.state.as_str()),
            (None, Some(signal)) => format!("{} (signal {signal})", r.state.as_str()),
            (None, None) => r.state.as_str().to_string(),
        },
        other => other.as_str().to_string(),
    }
}

fn format_mb(bytes: u64) -> String {
    let mb = bytes as f64 / MB;
    if mb < 10.0 {
        format!("{mb:.1} MB")
    } else {
        format!("{mb:.0} MB")
    }
}

/// Bytes as GB from one gigabyte up, else MB; the store footer and `gc` use it.
fn format_size(bytes: u64) -> String {
    let gb = bytes as f64 / GB;
    if gb >= 1.0 {
        format!("{gb:.1} GB")
    } else {
        format_mb(bytes)
    }
}

/// A file size: bytes, KB or MB.
fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MB {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format_mb(bytes)
    }
}

fn format_secs(secs: Option<f64>) -> String {
    match secs {
        Some(s) if s < 60.0 => format!("{s:.1} s"),
        Some(s) => format_duration(Duration::from_secs_f64(s)),
        None => "-".into(),
    }
}

fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

/// Prints rows under headers, each column padded to its widest cell. The last column is not padded.
fn print_table(headers: &[&str], rows: &[Vec<String>]) {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let line = |cells: &[String]| {
        let parts: Vec<String> = cells
            .iter()
            .enumerate()
            .map(|(i, c)| {
                if i + 1 == cells.len() {
                    c.clone()
                } else {
                    format!("{c:<w$}", w = widths[i])
                }
            })
            .collect();
        println!("{}", parts.join("  ").trim_end());
    };
    let header: Vec<String> = headers.iter().map(|h| h.to_string()).collect();
    line(&header);
    for row in rows {
        line(row);
    }
}

/// `sim result`: converts the file like `show_simulation` and prints a summary of what the card would draw.
fn show_result(path: PathBuf, fields: &[String], json: bool) -> anyhow::Result<bool> {
    use physical_sim_results::{Component, FieldRequest, Request};
    let mut req = Request::new(path);
    for f in fields {
        let (name, comp) = f.split_once(':').unwrap_or((f, "auto"));
        let mut r = FieldRequest::new(name);
        r.component = match comp {
            "auto" => Component::Auto,
            "magnitude" => Component::Magnitude,
            "von_mises" => Component::VonMises,
            "max_principal" => Component::MaxPrincipal,
            "min_principal" => Component::MinPrincipal,
            i => Component::Index(i.parse().map_err(|_| {
                anyhow::anyhow!(
                    "`{comp}` is not a component: use magnitude, von_mises, max_principal, min_principal or an index"
                )
            })?),
        };
        req.fields.push(r);
    }
    let r = physical_sim_results::convert(&req)?;
    if json {
        let summary = serde_json::json!({
            "times": r.times,
            "time_unit": r.time_unit,
            "bbox": r.bbox,
            "fields": r.fields,
            "objects": r.objects.iter().map(|o| serde_json::json!({
                "name": o.name, "role": o.role, "vertices": o.vertex_count(),
                "triangles": o.triangles.len() / 3, "lines": o.strips.len().saturating_sub(1),
            })).collect::<Vec<_>>(),
            "bodies": r.bodies.iter().map(|b| &b.name).collect::<Vec<_>>(),
            "particles": r.particles.iter().map(|p| &p.name).collect::<Vec<_>>(),
            "series": r.series.iter().map(|s| &s.name).collect::<Vec<_>>(),
            "numbers": r.number_count(),
            "notes": r.notes,
        });
        println!("{}", serde_json::to_string_pretty(&summary)?);
        return Ok(true);
    }
    let (first, last) = (r.times[0], r.times[r.times.len() - 1]);
    println!(
        "{} step(s), t = {first} to {last} {}",
        r.times.len(),
        r.time_unit
    );
    let b = r.bbox;
    if !b.is_empty() {
        println!(
            "size {} x {} x {}",
            significant(b.max[0] - b.min[0]),
            significant(b.max[1] - b.min[1]),
            significant(b.max[2] - b.min[2])
        );
    }
    for o in &r.objects {
        let role = serde_json::to_value(o.role)?;
        println!(
            "{:<12} {:<12} {} vertices, {} triangles, {} lines",
            o.name,
            role.as_str().unwrap_or(""),
            o.vertex_count(),
            o.triangles.len() / 3,
            o.strips.len().saturating_sub(1)
        );
    }
    for f in &r.fields {
        println!(
            "field  {:<28} {} to {} {}",
            f.label,
            significant(f.range[0]),
            significant(f.range[1]),
            f.unit
        );
    }
    for b in &r.bodies {
        println!("body   {}", b.name);
    }
    for p in &r.particles {
        let n = p.positions.first().map_or(0, |v| v.len() / 3);
        println!("particles {} ({n})", p.name);
    }
    for s in &r.series {
        println!("plot   {} ({} points)", s.name, s.x.len());
    }
    for n in &r.notes {
        println!("note   {n}");
    }
    Ok(true)
}

/// `x` with four significant digits, in scientific notation when very small or large.
fn significant(x: f64) -> String {
    if x == 0.0 || !x.is_finite() {
        return x.to_string();
    }
    let decimals = 3 - x.abs().log10().floor() as i32;
    if (0..=8).contains(&decimals) {
        format!("{x:.*}", decimals as usize)
    } else if decimals < 0 && decimals > -6 {
        format!("{x:.0}")
    } else {
        format!("{x:.3e}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_as_people_expect() {
        assert_eq!(format_size(3 * 1024 * 1024 * 1024), "3.0 GB");
        assert_eq!(format_size(86 * 1024 * 1024), "86 MB");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KB");
    }

    #[test]
    fn a_failed_install_line_carries_the_error() {
        let line = last_install_line(&LastInstall {
            started_at: "2026-12-08T10:00:00Z".into(),
            ended_at: "2026-12-08T10:02:30Z".into(),
            outcome: InstallOutcome::Failed,
            error: Some("the smoke check failed".into()),
            pid: 1,
        });
        assert_eq!(line, "failed 2026-12-08 10:02: the smoke check failed");
    }
}
