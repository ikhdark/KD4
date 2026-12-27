//! Shared Code Mode receipt labels. Wire strings remain case-sensitive.
pub(crate) use codex_protocol::wire_status;
pub use codex_protocol::artifact::RetrievalAvailability;

wire_status!(CellState {
    InProgress => "in_progress",
    Yielded => "yielded",
    Terminated => "terminated",
    Failed => "failed",
    Completed => "completed",
    // New input stopped the script before its next call.
    Interrupted => "interrupted",
});

impl CellState {
    pub const fn is_terminal(self) -> bool {
        match self {
            Self::InProgress | Self::Yielded => false,
            Self::Terminated | Self::Failed | Self::Completed | Self::Interrupted => true,
        }
    }
}

// Transport completion alone says nothing about tool success.
wire_status!(NestedTransportOutcome {
    Completed => "transport_completed",
    Failed => "transport_failed",
    Panicked => "panicked",
});

impl NestedTransportOutcome {
    pub fn from_result<T, E>(response: &Result<T, E>) -> Self {
        match response {
            Ok(_) => Self::Completed,
            Err(_) => Self::Failed,
        }
    }
}

// Aggregate effects are independent of success and individual manifest entries.
wire_status!(PatchOutcome {
    Committed => "committed",
    Unchanged => "unchanged",
    Failed => "failed",
    Unknown => "unknown",
});

wire_status!(PatchChangeKind {
    Add => "add",
    Delete => "delete",
    Update => "update",
});

wire_status!(ToolHistoryPersistence {
    Queued => "queued",
    Unavailable => "unavailable",
});
