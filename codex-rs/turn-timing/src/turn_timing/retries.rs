//! Content-free retry decisions. A plan is not evidence of transport entry.
use serde::Serialize;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_protocol::protocol::TurnTimingAttemptKind;

use super::{TurnTimingState, TurnTimingStateInner};

static NEXT_DECISION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryTrigger {
    Connection,
    Http,
    Timeout,
    Stream,
    Capacity,
    WebsocketRejected,
    UsageLimit,
    MissingCredentials,
    Authentication,
    Other,
}

/// Which stream failure a `Stream`-triggered decision answered.
/// `null` means no stream failure.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryStreamFailureClass {
    /// The provider went silent past the idle or model-progress deadline.
    IdleTimeout,
    /// The provider sent a WebSocket close frame mid-response.
    WebsocketClose,
    /// Any other transport or read failure, including a connection that ended
    /// without a close frame.
    Transport,
    /// A stream error without transport facts: a provider-declared retryable
    /// event, or a response stream that ended before completion.
    StreamError,
    /// A provider-declared incomplete response.
    IncompleteResponse,
}

/// Allowlisted facts only: an enum, a boolean and a numeric close code.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct RetryStreamFailure {
    pub class: RetryStreamFailureClass,
    /// RFC 6455 connection close code; 1005 when the frame carried none.
    pub close_code: Option<u16>,
    /// The close code invites another connection.
    pub reconnectable_close: bool,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryAction {
    Replay,
    Reconnect,
    NetworkRecovery,
    WebsocketRepair,
    AccountRecovery,
    TransportRetry,
    AuthRecovery,
}

/// The result-bound source entered its physical transport. Not a socket-write receipt.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetrySourceDispatch {
    TransportEntered,
}

/// Positive provider acceptance tied to the same physical source stream.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetrySourceAcceptance {
    ResponseCreated,
}

#[derive(Clone, Debug, Serialize)]
pub struct RetryDecision {
    schema_version: u16,
    clock_id: &'static str,
    decision_id: u64,
    phase: &'static str,
    trigger: RetryTrigger,
    http_status: Option<u16>,
    stream_failure: Option<RetryStreamFailure>,
    action: RetryAction,
    generation_index: Option<u32>,
    source_sampling_request_id: Option<String>,
    source_physical_attempt_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_dispatch: Option<RetrySourceDispatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_acceptance: Option<RetrySourceAcceptance>,
    executed_sampling_request_id: Option<String>,
    executed_physical_attempt_id: Option<String>,
    started_ns: u128,
    ended_ns: Option<u128>,
    planned_backoff_ns: Option<u128>,
    actual_backoff_ns: u128,
    /// Includes backoff. Never add these two durations together.
    elapsed_ns: u128,
    #[serde(skip)]
    wait_started_ns: Option<u128>,
}

impl RetryDecision {
    fn emit(&self) {
        // Only enums, local identities and numeric timing enter this record.
        // Error messages, URLs, headers, account IDs and credentials never do.
        // Defer serialization to the original event's field evaluation.
        tracing::info!(
            target: "codex_core::turn_timing::retries",
            {
                event.name = "codex.retry_decision",
                retry_decision_json = %{
                    let Ok(record) = serde_json::to_string(self) else {
                        return;
                    };
                    record
                },
            },
            "retry decision observation"
        );
    }
}

#[derive(Clone, Debug, Default)]
pub struct RetryDecisionLedger {
    pending: Option<RetryDecision>,
    history: std::collections::VecDeque<RetryDecision>,
    actual_decisions: u64,
    dropped_decisions: u64,
}

pub struct RetrySource {
    pub sampling_request_id: String,
    pub physical_attempt_id: String,
    pub dispatch: Option<RetrySourceDispatch>,
    pub acceptance: Option<RetrySourceAcceptance>,
}

pub struct RetryPlan<'a> {
    pub generation_index: Option<u32>,
    pub clock_id: &'static str,
    pub trigger: RetryTrigger,
    pub http_status: Option<u16>,
    pub stream_failure: Option<RetryStreamFailure>,
    pub action: RetryAction,
    pub source: Option<&'a RetrySource>,
    /// None means the account/network recovery deadline is not a scheduled sleep.
    pub backoff_ns: Option<u128>,
}

pub struct RetryExecution<'a> {
    pub generation_index: Option<u32>,
    pub sampling_request_id: &'a str,
    pub physical_attempt_id: &'a str,
}

impl RetryDecisionLedger {
    /// Close only the abandoned generation's plan, preserving its original
    /// relation. An unscoped startup plan is still eligible for the next dispatch.
    pub fn finish_undispatched_generation(&mut self, now_ns: u128, generation_index: u32, emit: bool) {
        if self
            .pending
            .as_ref()
            .is_some_and(|decision| decision.generation_index == Some(generation_index))
        {
            self.finish_inner(now_ns, None, emit);
        }
    }

    pub fn plan(&mut self, now_ns: u128, plan: RetryPlan<'_>) {
        self.finish(now_ns, None);
        self.actual_decisions = self.actual_decisions.saturating_add(1);
        let decision = RetryDecision {
            schema_version: 2,
            clock_id: plan.clock_id,
            decision_id: NEXT_DECISION_ID.fetch_add(1, Ordering::Relaxed),
            phase: "planned",
            trigger: plan.trigger,
            http_status: plan.http_status,
            stream_failure: plan.stream_failure,
            action: plan.action,
            generation_index: plan.generation_index,
            source_sampling_request_id: plan.source.map(|source| source.sampling_request_id.clone()),
            source_physical_attempt_id: plan.source.map(|source| source.physical_attempt_id.clone()),
            source_dispatch: plan.source.and_then(|source| source.dispatch),
            source_acceptance: plan.source.and_then(|source| source.acceptance),
            executed_sampling_request_id: None,
            executed_physical_attempt_id: None,
            started_ns: now_ns,
            ended_ns: None,
            planned_backoff_ns: plan.backoff_ns,
            actual_backoff_ns: 0,
            elapsed_ns: 0,
            wait_started_ns: None,
        };
        decision.emit();
        self.pending = Some(decision);
    }

    pub fn begin_wait(&mut self, now_ns: u128) {
        if let Some(decision) = self.pending.as_mut() {
            decision.wait_started_ns.get_or_insert(now_ns);
        }
    }

    pub fn end_wait(&mut self, now_ns: u128) {
        if let Some(decision) = self.pending.as_mut()
            && let Some(start) = decision.wait_started_ns.take()
        {
            decision.actual_backoff_ns = decision
                .actual_backoff_ns
                .saturating_add(now_ns.saturating_sub(start));
        }
    }

    pub fn finish(&mut self, now_ns: u128, execution: Option<RetryExecution<'_>>) {
        self.finish_inner(now_ns, execution, /*emit*/ true);
    }

    fn finish_inner(&mut self, now_ns: u128, execution: Option<RetryExecution<'_>>, emit: bool) {
        self.end_wait(now_ns);
        let Some(mut decision) = self.pending.take() else {
            return;
        };
        decision.ended_ns = Some(now_ns);
        decision.elapsed_ns = now_ns.saturating_sub(decision.started_ns);
        decision.phase = if let Some(execution) = execution.filter(|execution| {
            decision.generation_index.is_none()
                || execution.generation_index == decision.generation_index
        }) {
            decision.executed_sampling_request_id = Some(execution.sampling_request_id.to_owned());
            decision.executed_physical_attempt_id = Some(execution.physical_attempt_id.to_owned());
            "executed"
        } else {
            "not_executed"
        };
        if emit {
            decision.emit();
        }
        if self.history.len() == 256 {
            self.history.pop_front();
            self.dropped_decisions = self.dropped_decisions.saturating_add(1);
        }
        self.history.push_back(decision);
    }

    pub fn measurement_snapshot(&self, origin_ns: Option<u128>) -> serde_json::Value {
        let rows = self
            .history
            .iter()
            .chain(self.pending.iter())
            .filter_map(|decision| {
                let origin = origin_ns?;
                let mut row = serde_json::to_value(decision).ok()?;
                // Startup prewarm can plan a retry before the turn that executes it.
                // Keep its original bounds; clip only the turn-local projection.
                let turn_time = |ns: u128| ns.saturating_sub(origin) as f64 / 1e9;
                row["starts_before_turn"] = serde_json::json!(decision.started_ns < origin);
                row["start_time"] = serde_json::json!(turn_time(decision.started_ns));
                row["end_time"] = serde_json::json!(decision.ended_ns.map(turn_time));
                Some(row)
            })
            .collect::<Vec<_>>();
        serde_json::json!({"actualCount":self.actual_decisions, "dropped":self.dropped_decisions,
            "complete":self.dropped_decisions == 0 && rows.len() as u64 == self.actual_decisions, "rows":rows})
    }
}

impl TurnTimingState {
    pub fn record_sampling_retry(&self) {
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        state.legacy.record_sampling_retry();
        state.record_model_retry();
    }

    pub fn record_model_retry(&self) {
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        state.record_model_retry();
    }

    /// A policy choice is resolved only by a physical transport-entry callback.
    pub fn record_retry_decision(
        &self,
        trigger: RetryTrigger,
        http_status: Option<u16>,
        action: RetryAction,
        backoff: Option<Duration>,
    ) {
        self.record_retry_decision_with_stream_failure(trigger, http_status, None, action, backoff);
    }

    /// Legacy attribution for callers without result-bound source plumbing.
    pub fn record_retry_decision_with_stream_failure(
        &self,
        trigger: RetryTrigger,
        http_status: Option<u16>,
        stream_failure: Option<RetryStreamFailure>,
        action: RetryAction,
        backoff: Option<Duration>,
    ) {
        self.record_retry_decision_inner(
            trigger, http_status, stream_failure, action, backoff,
            |state| {
                if matches!(trigger, RetryTrigger::MissingCredentials) {
                    return None;
                }
                let request = state.model_requests.last()?;
                let attempt = request.physical_attempt_ids.iter().rev()
                    .find(|id| request.dispatched_attempt_ids.contains(*id))?;
                Some(RetrySource {
                    sampling_request_id: request.sampling_request_id.clone()?,
                    physical_attempt_id: attempt.clone(),
                    dispatch: None,
                    acceptance: None,
                })
            },
        );
    }

    /// Records an exact result-bound transport entry if this turn owns it.
    /// None means unknown or pre-entry; never fall back to an older entry.
    pub fn record_retry_decision_for_source(
        &self,
        source: Option<&codex_api::ResponseAttemptIdentity>,
        trigger: RetryTrigger,
        http_status: Option<u16>,
        stream_failure: Option<RetryStreamFailure>,
        action: RetryAction,
        backoff: Option<Duration>,
    ) {
        self.record_retry_decision_inner(
            trigger, http_status, stream_failure, action, backoff,
            |state| {
                let source = source?;
                let request = state.model_requests.last()?;
                (Some(request.generation_index) == state.current_generation_index
                    && request.sampling_request_id.as_deref() == Some(source.sampling_request_id.as_str())
                    && request.dispatched_attempt_ids.contains(&source.physical_attempt_id))
                .then(|| RetrySource {
                    sampling_request_id: source.sampling_request_id.clone(),
                    physical_attempt_id: source.physical_attempt_id.clone(),
                    dispatch: Some(RetrySourceDispatch::TransportEntered),
                    acceptance: request.retry_source_response_created_ids
                        .contains(&source.physical_attempt_id)
                        .then_some(RetrySourceAcceptance::ResponseCreated),
                })
            },
        );
    }

    fn record_retry_decision_inner(
        &self,
        trigger: RetryTrigger,
        http_status: Option<u16>,
        stream_failure: Option<RetryStreamFailure>,
        action: RetryAction,
        backoff: Option<Duration>,
        resolve_source: impl FnOnce(&TurnTimingStateInner) -> Option<RetrySource>,
    ) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() {
            return;
        }
        let source = resolve_source(&state);
        let now_ns = self.clock.sample().time.monotonic_ns;
        let generation_index = state.current_generation_index;
        state.retry_decisions.plan(now_ns, RetryPlan {
            generation_index,
            clock_id: codex_protocol::timing::process_clock_domain_id(),
            trigger,
            http_status,
            stream_failure,
            action,
            source: source.as_ref(),
            backoff_ns: backoff.map(|duration| duration.as_nanos()),
        });
        if state.activity.retry > 0 {
            state.retry_decisions.begin_wait(now_ns);
        }
        // Publish only an admitted plan. Use the ledger's identity and owner
        // timestamp, not the journal enqueue time or a later dispatch.
        if self.runtime_async_observations_enabled()
            && let Some(decision) = state.retry_decisions.pending.clone()
        {
            drop(state);
            self.observe_runtime_queued("recovery_retry_decision", &decision.decision_id.to_string(),
                serde_json::json!({
                    "decision_id":decision.decision_id, "generation_index":decision.generation_index,
                    "owner_at_ns":decision.started_ns, "phase":decision.phase,
                    "source_sampling_request_id":decision.source_sampling_request_id,
                    "source_physical_attempt_id":decision.source_physical_attempt_id,
                    "trigger":decision.trigger, "http_status":decision.http_status,
                    "stream_failure":decision.stream_failure, "action":decision.action,
                    "requested_backoff_ns":decision.planned_backoff_ns,
                }));
        }
    }
}

impl TurnTimingStateInner {
    fn record_model_retry(&mut self) {
        self.next_attempt_kind = TurnTimingAttemptKind::Retry;
    }
}
