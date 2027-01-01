//! Shared wire vocabulary for owner snapshots and subscriptions.
use crate::tools::context::ExecShutdownStatus;

// Keep schema order and serialized spellings together. Only statuses read
// back from retained records need to classify arbitrary wire strings.
macro_rules! observation_values {
    ($name:ident { $($variant:ident),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
        #[serde(rename_all = "snake_case")]
        pub(crate) enum $name { $($variant),+ }

        impl $name {
            pub(crate) const ALL: &'static [Self] = &[$(Self::$variant),+];
        }
    };
}

codex_protocol::wire_status!(ObservationStatus {
    Running => "running",
    Exited => "exited",
    Uncertain => "uncertain",
    Unavailable => "unavailable",
});

impl ObservationStatus {
    pub(crate) fn retained(exited: bool, shutdown: Option<ExecShutdownStatus>) -> Self {
        if exited && !shutdown.is_some_and(ExecShutdownStatus::is_pending) {
            Self::Exited
        } else {
            Self::Uncertain
        }
    }
}

observation_values!(EventExitStatus { Exited, TimedOut, Unavailable, NotObserved });
observation_values!(SubscriptionEnd { Events, Timeout, TurnHandoff });
observation_values!(ProcessEventKind { OutputMatch, OutputGap, Exited, Failed });
observation_values!(ObservedStream { Stdout, Stderr, Unknown });
observation_values!(OutputGapReason { OutputUnavailable, HistoryExpired, HistoryUnavailable });

/// Exit and failure can coexist. An exit code can be absent even on confirmed exit.
#[derive(Default)]
pub(crate) struct EventLifecycle {
    pub(crate) exited: bool,
    pub(crate) exit_code: Option<i32>,
    pub(crate) failure: Option<String>,
    pub(crate) history_expired: bool,
}

impl EventLifecycle {
    pub(crate) fn exit_status(&self, end: SubscriptionEnd) -> EventExitStatus {
        if self.exited {
            EventExitStatus::Exited
        } else if self.failure.is_some() || self.history_expired {
            EventExitStatus::Unavailable
        } else {
            match end {
                SubscriptionEnd::Timeout => EventExitStatus::TimedOut,
                SubscriptionEnd::Events | SubscriptionEnd::TurnHandoff => EventExitStatus::NotObserved,
            }
        }
    }
}
