//! Calling the agent back when a print ends.
//!
//! `start_print` takes the id of the thread the agent runs in. The server remembers it with the request and, when
//! the print ends, sends that thread a message (see `physical-server`'s `notify` module). The tool layer only
//! needs this one door; what stores the thread and how the message travels is the server's business.

use physical_types::PrintRequestId;

/// What `start_print` calls to ask for a callback.
pub trait PrintCallbacks: Send + Sync {
    /// Remember that `thread_id` wants a message when `request_id` ends. An `Err` is shown to the agent as "no
    /// callback was set"; the print is already running by then and is not affected.
    fn register(&self, request_id: &PrintRequestId, thread_id: &str) -> Result<(), String>;
}

/// A thread id is what T3 Code gives (`$T3CODE_THREAD_ID`, a UUID). Checked here so a wrong value is refused
/// before the print starts, not discovered at the end of it.
pub(crate) fn valid_thread_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('-')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[cfg(test)]
mod tests {
    use super::valid_thread_id;

    #[test]
    fn thread_ids_are_plain_tokens() {
        assert!(valid_thread_id("c643b838-ced7-4bbf-b6b3-5b9cf4377ec6"));
        assert!(!valid_thread_id(""));
        assert!(!valid_thread_id("a b"));
        assert!(!valid_thread_id("--help"));
        assert!(!valid_thread_id("a b"));
        assert!(!valid_thread_id("x;rm"));
        assert!(!valid_thread_id(&"a".repeat(65)));
    }
}
