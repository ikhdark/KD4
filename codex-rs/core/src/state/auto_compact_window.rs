//! Tracks the compaction window's identity, prefill and observed cache credit.

use codex_protocol::protocol::TokenUsage;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AutoCompactWindowIds {
    pub(crate) first_window_id: Uuid,
    pub(crate) previous_window_id: Option<Uuid>,
    pub(crate) window_id: Uuid,
}

impl AutoCompactWindowIds {
    pub(crate) fn new_initial() -> Self {
        let window_id = Uuid::now_v7();
        Self {
            first_window_id: window_id,
            previous_window_id: None,
            window_id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AutoCompactWindowSnapshot {
    pub(crate) prefill_input_tokens: Option<i64>,
    /// Estimated reusable prefix, bounded by observed cache hits, not total prefill.
    pub(crate) fixed_prefix_tokens: Option<i64>,
    /// Input of the first request after the summary that opened this window.
    pub(crate) after_summary_tokens: Option<i64>,
}

/// What the provider measured for the first request of a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FirstRequestInput {
    pub(crate) tokens: i64,
    pub(crate) cached_tokens: i64,
}

impl FirstRequestInput {
    pub(crate) fn from_usage(usage: &TokenUsage) -> Self {
        Self {
            tokens: usage.input_tokens.max(0),
            cached_tokens: usage.known_cached_input().unwrap_or(0),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoCompactWindowPrefill {
    ServerObserved(FirstRequestInput),
    Estimated(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AutoCompactWindow {
    window_number: u64,
    ids: AutoCompactWindowIds,
    /// Turn cancellation stops the request but does not open another opportunity.
    pub(super) ahead_attempted: bool,
    /// Absolute input-token baseline for the current compaction window.
    ///
    /// `body_after_prefix` subtracts this from later active-context usage. It is
    /// not the growth itself; server-observed usage replaces estimated
    /// resume/recompute baselines when available.
    prefill_input_tokens: Option<AutoCompactWindowPrefill>,
}

impl AutoCompactWindow {
    pub(super) fn new_with_ids(ids: AutoCompactWindowIds) -> Self {
        Self {
            window_number: 0,
            ids,
            ahead_attempted: false,
            prefill_input_tokens: None,
        }
    }

    pub(super) fn clear_prefill(&mut self) {
        self.prefill_input_tokens = None;
    }

    pub(super) fn window_number(&self) -> u64 {
        self.window_number
    }

    pub(super) fn restore(&mut self, window_number: u64, ids: AutoCompactWindowIds) {
        if self.ids.window_id != ids.window_id {
            self.ahead_attempted = false;
        }
        self.window_number = window_number;
        self.ids = ids;
    }

    pub(super) fn advance(&mut self) -> (u64, AutoCompactWindowIds) {
        self.window_number = self.window_number.saturating_add(1);
        self.ids.previous_window_id = Some(self.ids.window_id);
        self.ids.window_id = Uuid::now_v7();
        self.ahead_attempted = false;
        self.prefill_input_tokens = None;
        (self.window_number, self.ids)
    }

    /// Records the request-input side of the first server usage sample. The
    /// sampled output from that response is body growth and should remain
    /// counted against the scoped auto-compact budget.
    pub(super) fn ensure_server_observed_prefill_from_usage(&mut self, usage: &TokenUsage) {
        if matches!(
            self.prefill_input_tokens,
            Some(AutoCompactWindowPrefill::ServerObserved(_))
        ) {
            return;
        }

        self.prefill_input_tokens = Some(AutoCompactWindowPrefill::ServerObserved(
            FirstRequestInput::from_usage(usage),
        ));
    }

    /// Reinstates the window's own first usage sample after its history was
    /// rebuilt from the rollout. A later request must not replace it.
    pub(super) fn restore_server_observed_prefill(&mut self, first: FirstRequestInput) {
        self.prefill_input_tokens = Some(AutoCompactWindowPrefill::ServerObserved(first));
    }

    pub(super) fn set_estimated_prefill(&mut self, tokens: i64) {
        if self.prefill_input_tokens.is_some() {
            return;
        }

        self.prefill_input_tokens = Some(AutoCompactWindowPrefill::Estimated(tokens.max(0)));
    }

    pub(super) fn snapshot(&self) -> AutoCompactWindowSnapshot {
        let measured = match self.prefill_input_tokens {
            Some(AutoCompactWindowPrefill::ServerObserved(first)) => Some(first),
            Some(AutoCompactWindowPrefill::Estimated(_)) | None => None,
        };
        let follows_summary = self.window_number > 0;
        AutoCompactWindowSnapshot {
            prefill_input_tokens: match self.prefill_input_tokens {
                Some(AutoCompactWindowPrefill::Estimated(tokens)) => Some(tokens),
                _ => measured.map(|first| first.tokens),
            },
            // Initial user input is variable too. Keep the entire first input
            // for scope accounting, but never price all of it as a cache hit.
            fixed_prefix_tokens: measured.map(|first| first.cached_tokens.clamp(0, first.tokens)),
            after_summary_tokens: measured.filter(|_| follows_summary).map(|first| first.tokens),
        }
    }

    /// The request input of the window's first server usage sample. An estimated
    /// resume/recompute baseline covers history only, not a full prepared request.
    pub(super) fn server_observed_prefill_input_tokens(&self) -> Option<i64> {
        match self.prefill_input_tokens {
            Some(AutoCompactWindowPrefill::ServerObserved(first)) => Some(first.tokens),
            Some(AutoCompactWindowPrefill::Estimated(_)) | None => None,
        }
    }
}

