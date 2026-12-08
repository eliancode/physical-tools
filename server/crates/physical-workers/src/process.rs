//! Child processes the server supervises: each runs in its own process group, so killing it also kills whatever it
//! started (an AppImage's runtime, a Python worker's subprocesses).

use std::process::Stdio;
use tokio::process::Command;

/// A command in a new process group, with no stdin unless the caller sets one, killed if its handle is dropped.
pub(crate) fn command(program: &str, args: &[String]) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    cmd
}

/// SIGKILL the process group led by `pid` (the child's pid is its group id, see `command`).
pub(crate) fn kill_group(pid: Option<u32>) {
    let Some(pid) = pid.and_then(|p| i32::try_from(p).ok()).filter(|p| *p > 1) else {
        return;
    };
    // SAFETY: kill(2) with a negative pid signals a process group; it touches no memory of ours.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
}

/// Why a program could not be started, for `WorkerError::Unavailable`.
pub(crate) fn spawn_failure(program: &str, err: &std::io::Error) -> String {
    match err.kind() {
        std::io::ErrorKind::NotFound => format!("`{program}` was not found ({err})"),
        std::io::ErrorKind::PermissionDenied => format!("`{program}` is not executable ({err})"),
        _ => format!("`{program}` could not be started: {err}"),
    }
}
