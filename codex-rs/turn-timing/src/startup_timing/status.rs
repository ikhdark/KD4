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
    PrewarmWinner,
    PrewarmTransportWinner,
    StaleIncompatible,
    Disabled,
    OrdinaryDispatchWinner,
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
            Self::PrewarmWinner => "prewarm_winner",
            Self::PrewarmTransportWinner => "prewarm_transport_winner",
            Self::StaleIncompatible => "stale_incompatible",
            Self::Disabled => "disabled",
            Self::OrdinaryDispatchWinner => "ordinary_dispatch_winner",
        }
    }
}

impl PrewarmStatus {
    pub const fn claim_label(self) -> &'static str {
        match self {
            Self::PrewarmWinner => "ready_compatible_reuse",
            Self::PrewarmTransportWinner => "ready_transport_reuse",
            other => other.as_str(),
        }
    }
}
