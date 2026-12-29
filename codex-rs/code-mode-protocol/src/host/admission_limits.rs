//! Owns the request limits of a host with their refusal texts.

/// Operation requests a host runs at once; it rejects requests beyond this.
pub const MAX_IN_FLIGHT_REQUESTS: usize = 256;

/// Pre-admission refusal. An automatic termination can retry this exact
/// response; a refused session close instead reports SESSION_SHUTDOWN_PENDING.
pub const REQUEST_CAPACITY: &str = "code-mode host has too many in-flight requests";

/// Additional operation capacity for termination and session shutdown.
pub const MAX_CONTROL_REQUESTS: usize = 16;

/// Delegate requests a host leaves awaiting client responses at once;
/// further nested calls fail inside the host without reaching the client.
pub const MAX_PENDING_DELEGATE_REQUESTS: usize = 256;

/// Per-host bound on retained session storage, independent of active cells.
pub const MAX_OPEN_SESSIONS: usize = 256;

/// The host rejected an open before admitting that session. The client may
/// open it on another host without replaying a cell. The client compares this text.
pub const SESSION_OPEN_CAPACITY: &str = "code-mode host has too many open sessions";
