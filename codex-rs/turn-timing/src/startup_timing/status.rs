#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutorStatus {
    NotObserved,
    Pending,
    Failed,
    Deferred,
    Ready,
    NotStarted,
}

impl ExecutorStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotObserved => "not_observed",
            Self::Pending => "pending",
            Self::Failed => "failed",
            Self::Deferred => "deferred",
            Self::Ready => "ready",
            Self::NotStarted => "not_started",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrewarmStatus {
    Cancelled,
    NotReady,
    Ready,
    TransportNotPrepared,
    Failed,
    JoinFailed,
    TransportReady,
    TransportFailed,
    RouterPrepared,
    RouterDiscarded,
    InProgressAtCutoff,
}

impl PrewarmStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::NotReady => "not_ready",
            Self::Ready => "ready",
            Self::TransportNotPrepared => "transport_not_prepared",
            Self::Failed => "failed",
            Self::JoinFailed => "join_failed",
            Self::TransportReady => "transport_ready",
            Self::TransportFailed => "transport_failed",
            Self::RouterPrepared => "router_prepared",
            Self::RouterDiscarded => "router_discarded",
            Self::InProgressAtCutoff => "in_progress_at_cutoff",
        }
    }
}
