#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PhaseOutcome {
    Acquired,
    Returned,
    Loaded,
    Error,
    Prepared,
    Completed,
    Ok,
    Allowed,
    Denied,
    Cancelled,
    JoinError,
    TimedOut,
    Assembled,
    OwnerReturned,
    FencedAndQueuePaused,
    InterruptClaimed,
    TargetNoLongerActive,
}

impl PhaseOutcome {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Acquired => "acquired",
            Self::Returned => "returned",
            Self::Loaded => "loaded",
            Self::Error => "error",
            Self::Prepared => "prepared",
            Self::Completed => "completed",
            Self::Ok => "ok",
            Self::Allowed => "allowed",
            Self::Denied => "denied",
            Self::Cancelled => "cancelled",
            Self::JoinError => "join_error",
            Self::TimedOut => "timed_out",
            Self::Assembled => "assembled",
            Self::OwnerReturned => "owner_returned",
            Self::FencedAndQueuePaused => "fenced_and_queue_paused",
            Self::InterruptClaimed => "interrupt_claimed",
            Self::TargetNoLongerActive => "target_no_longer_active",
        }
    }
}

impl PhaseOutcome {
    pub(super) fn for_result<T, E>(self, result: &Result<T, E>) -> Self {
        if result.is_ok() { self } else { Self::Error }
    }
}

pub(super) fn finish_phase(
    span: Option<codex_protocol::timing::observations::Span>,
    outcome: PhaseOutcome,
) {
    if let Some(span) = span {
        span.finish(outcome.as_str(), serde_json::Value::Null);
    }
}
