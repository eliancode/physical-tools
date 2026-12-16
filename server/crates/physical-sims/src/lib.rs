//! Simulation manager: a package manager for simulation engines. The catalog lists what can be installed, the store
//! holds the installs on disk, and `install` resolves and links conda-forge packages in process with rattler. Agents
//! reach it through the MCP server; the CLI uses the same functions, so both see one store.

pub mod catalog;
pub mod error;
pub mod install;
pub mod pypi;
pub mod runs;
pub mod source;
pub mod status;
pub mod store;

pub use catalog::{
    Catalog, Check, DOMAINS, Gpu, RESULT_FORMATS, Results, Simulator, Source, Usage, host_platform,
    validate,
};
pub use error::SimError;
pub use install::{
    InstallOpts, activated_env, base_env, gc, install, last_install, status, uninstall,
    uninstall_frees, verify,
};
pub use runs::{
    DEFAULT_TIMEOUT, FileChange, FileKind, LogPaths, MAX_ASSUMPTIONS_CHARS, MAX_PURPOSE_CHARS,
    MAX_TIMEOUT, Purpose, RunManager, RunRecord, RunRequest, RunState, RunView, running_runs,
};
pub use status::{SimStatus, Status};
pub use store::{
    DiskUsage, InstallOutcome, InstalledPackage, LastInstall, LockError, Phase, Progress, Receipt,
    SimLock, Store, disk_usage,
};
