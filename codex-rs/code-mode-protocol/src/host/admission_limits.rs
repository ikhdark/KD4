//! Admission limits, control statuses and their public diagnostics.

/// Operation requests a host runs at once; it rejects requests beyond this.
pub const MAX_IN_FLIGHT_REQUESTS: usize = 256;

/// Diagnostic for a request refused before admission.
pub const REQUEST_CAPACITY: &str = "code-mode host has too many in-flight requests";

/// Additional operation capacity for termination and session shutdown.
pub const MAX_CONTROL_REQUESTS: usize = 16;

/// Delegate requests a host leaves awaiting client responses at once;
/// further nested calls fail inside the host without reaching the client.
pub const MAX_PENDING_DELEGATE_REQUESTS: usize = 256;

/// Per-host bound on retained session storage, independent of active cells.
pub const MAX_OPEN_SESSIONS: usize = 256;

/// Diagnostic for a session open refused before admission.
pub const SESSION_OPEN_CAPACITY: &str = "code-mode host has too many open sessions";

/// Only a typed status can authorize a retry. A diagnostic, including an
/// identical string from a runtime or transport error, never does.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ControlStatus {
    /// No request permit was granted. Only automatic termination retries.
    RequestCapacity,
    /// No session was admitted. The client can try its other host.
    SessionOpenCapacity,
    /// Storage remains owned. Observe the same close again.
    SessionShutdownPending,
}

#[derive(Debug)]
pub enum HostRequestError {
    Status(ControlStatus),
    Failed(String),
}

impl HostRequestError {
    pub fn into_message(self) -> String {
        match self {
            Self::Status(ControlStatus::RequestCapacity) => REQUEST_CAPACITY.to_string(),
            Self::Status(ControlStatus::SessionOpenCapacity) => SESSION_OPEN_CAPACITY.to_string(),
            Self::Status(ControlStatus::SessionShutdownPending) => super::SESSION_SHUTDOWN_PENDING.to_string(),
            Self::Failed(message) => message,
        }
    }
}

impl From<String> for HostRequestError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}
