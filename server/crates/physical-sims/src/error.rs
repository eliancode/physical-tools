//! Errors of the simulation manager. Every message is written for an AI agent reader: it says what happened and the
//! next call to make, so the agent does not have to guess. The CLI prints the same text.

#[derive(Debug, thiserror::Error)]
pub enum SimError {
    #[error(
        "`{id}` is not in the simulator catalog. Known simulators: {}. Call `list_simulators` to see them with \
         their status.",
        known.join(", ")
    )]
    UnknownSimulator { id: String, known: Vec<String> },

    /// `install_hint` is the full sentence after the id, built by [`SimError::not_installed`].
    #[error("`{id}` is not installed. {install_hint}")]
    NotInstalled { id: String, install_hint: String },

    #[error(
        "`{id}` is broken: {reason}. Reinstall it with `install_simulator {{\"simulator\":\"{id}\",\"force\":true}}`."
    )]
    Broken { id: String, reason: String },

    /// The exclusive or shared lock of the simulator is held elsewhere. `what` completes the sentence "`x` is …".
    #[error("`{id}` is {what}.")]
    Busy { id: String, what: String },

    #[error(
        "Not enough disk space: the install needs {needed_mb} MB free (twice the simulator's size) and the disk \
         holding the store has {free_mb} MB free. Free disk space, or point `[sims] dir` in server.toml at a bigger \
         disk, then install again."
    )]
    NotEnoughDisk { needed_mb: u64, free_mb: u64 },

    #[error(
        "This machine ({platform}) cannot run `{id}`. It supports: {}. Pick a simulator that lists this platform.",
        supported.join(", ")
    )]
    UnsupportedPlatform {
        id: String,
        platform: String,
        supported: Vec<String>,
    },

    #[error(
        "`{id}` is already installed. Run it with `run_simulation`, or reinstall with `install_simulator` and \
         `force` set to true."
    )]
    AlreadyInstalled { id: String },

    /// The environment is left in place without a receipt, so its status is `broken` until a reinstall.
    #[error(
        "The smoke check of `{id}` failed, so the install did not complete and `{id}` is broken. Last lines of \
         the check output:\n{output}\nReinstall with `install_simulator` and `force` set to true after the cause \
         is fixed."
    )]
    CheckFailed { id: String, output: String },

    #[error(
        "Solving the conda environment failed: {0}. Check the specs in the simulator's catalog file."
    )]
    Solve(String),

    #[error(
        "Fetching or linking the packages failed: {0}. Run `install_simulator` again; downloads already made are kept in the cache."
    )]
    Download(String),

    /// The PyPI part of an install failed: resolving, a wheel that does not fit, or unpacking.
    #[error(
        "Installing the PyPI packages failed: {0}. Fix the entry's `pypi` or `specs` and install again."
    )]
    Pypi(String),

    /// A source build failed. `log` is the full build log.
    #[error(
        "Building `{id}` from source failed at step {step} (`{command}`). Last lines of the build log:\n{tail}\n\
         The whole log is in {log}."
    )]
    Build {
        id: String,
        step: usize,
        command: String,
        tail: String,
        log: String,
    },

    /// A `run` request that cannot be started as written: a bad program name, a relative or missing folder, a timeout
    /// out of range, or a malformed run id.
    #[error("The run request is not valid: {0}")]
    InvalidRequest(String),

    #[error(
        "`{program}` is not a program that `{id}` allows to run. Allowed: {}. Call `simulator_info` for its usage \
         notes, then run one of the allowed programs.",
        allowed.join(", ")
    )]
    ProgramNotAllowed {
        id: String,
        program: String,
        allowed: Vec<String>,
    },

    /// Allowed by the catalog, but the environment has no such executable (an incomplete or outdated install).
    #[error(
        "`{program}` is not in the environment of `{id}`. Its bin/ has: {}. Check the program name; if the \
         environment is incomplete, reinstall with `install_simulator` and `force` set to true.",
        if in_bin.is_empty() { "nothing".to_string() } else { in_bin.join(", ") }
    )]
    ProgramNotFound {
        id: String,
        program: String,
        in_bin: Vec<String>,
    },

    /// The server's `[sims] max_parallel_runs` limit is reached. `running` lists the runs holding the slots.
    #[error(
        "The server already runs {max} simulation(s) at once ({}). Wait for one to finish with `simulation_status`, \
         or stop one with `cancel_simulation`, then start this run again.",
        running.join(", ")
    )]
    TooManyRuns { max: usize, running: Vec<String> },

    #[error(
        "There is no run `{id}`. Call `simulation_status` without a run id to list the recent runs."
    )]
    RunNotFound { id: String },

    #[error(
        "Run `{id}` has already ended ({state}), so there is nothing to cancel. Its result is in \
         `simulation_status`."
    )]
    RunNotRunning { id: String, state: String },

    #[error("The built-in simulator catalog is invalid: {0}")]
    Catalog(String),

    #[error("The data in {what} is not valid: {detail}")]
    Data { what: String, detail: String },

    #[error("{what}: {source}. Check that the store directory is writable by this user.")]
    Io {
        what: String,
        #[source]
        source: std::io::Error,
    },
}

impl SimError {
    /// The `NotInstalled` error with the install call and its size, which is what agents need to act on it.
    pub fn not_installed(id: &str, approx_size_mb: u64) -> Self {
        SimError::NotInstalled {
            id: id.to_string(),
            install_hint: format!(
                "Install it with `install_simulator {{\"simulator\":\"{id}\"}}` (about {approx_size_mb} MB) or \
                 `physical-server sim install {id}`, then run again."
            ),
        }
    }

    /// Wraps an I/O error with a sentence about what was being done.
    pub fn io(what: impl Into<String>, source: std::io::Error) -> Self {
        SimError::Io {
            what: what.into(),
            source,
        }
    }

    /// The `Io` error for a path, used where the path is the useful detail.
    pub fn io_at(path: &std::path::Path, source: std::io::Error) -> Self {
        Self::io(format!("Cannot use `{}`", path.display()), source)
    }
}

/// Keeps the last `lines` lines of `text`, for error messages.
pub(crate) fn tail_lines(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}
