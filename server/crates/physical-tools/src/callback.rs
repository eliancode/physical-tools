//! Calling the agent back when its print moves in the queue or ends.
//!
//! `file_print_request` and `start_print` take the id of the thread the agent runs in. The server remembers it with the
//! request and sends that thread a message when the queue is reordered around it and when the print ends (see
//! `physical-server`'s `notify` module). The tool layer only needs this one door; what stores the thread and how
//! the message travels is the server's business.

use physical_types::PrintRequestId;

/// What the print tools call to ask for a callback.
pub trait PrintCallbacks: Send + Sync {
    /// Remember that `thread_id` wants to hear about `request_id`. An `Err` is shown to the agent as "no callback
    /// was set"; the print itself is not affected.
    fn register(&self, request_id: &PrintRequestId, thread_id: &str) -> Result<(), String>;
    /// The agent is about to take this request back itself, so nobody needs a message about its end. With a
    /// `thread_id`, only if that is the thread being called back. Returns the thread, to register again if the
    /// request stays after all.
    fn forget(&self, request_id: &PrintRequestId, thread_id: Option<&str>) -> Option<String>;
    /// `thread_id` has just seen these places (1 = next on its printer), because it reordered the queue itself.
    /// It needs no message about them.
    fn order_seen(&self, thread_id: &str, places: &[(PrintRequestId, usize)]);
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
