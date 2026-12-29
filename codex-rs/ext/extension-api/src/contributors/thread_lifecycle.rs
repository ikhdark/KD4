use crate::ExtensionData;

/// Input supplied when the host starts a runtime for a thread.
pub struct ThreadStartInput<'a, C> {
    /// Host configuration visible at thread start.
    pub config: &'a C,
    /// Store scoped to this thread runtime.
    pub thread_store: &'a ExtensionData,
}
