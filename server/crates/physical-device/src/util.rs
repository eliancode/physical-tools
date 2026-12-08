use std::sync::{Mutex, MutexGuard};
use tokio::task::JoinHandle;

/// A background task that is aborted when this guard is dropped, so a removed device never leaves one behind.
pub(crate) struct AbortOnDrop(pub JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Locks a std mutex, ignoring poisoning (the guarded state is always left consistent by its users).
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
