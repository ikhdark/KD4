//! Shared same-transport recovery for Responses requests.

mod account_change;
mod failure_class;

pub(crate) use account_change::AccountChangeWait;
pub(crate) use account_change::wait_for_account_change;

use std::time::Duration;

use crate::client::ModelClientSession;
use crate::retry::backoff_with_cap;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::turn_timing::retries::RetryAction;
use crate::turn_timing::retries::RetryStreamFailure;
use crate::turn_timing::retries::RetryTrigger;
use codex_http_client::RetryAfter;
use codex_model_client::client_common::ResponseAttemptIdentity;
use codex_protocol::error::CodexErr;
use codex_protocol::error::WebsocketRecoveryReason;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;
use tokio_util::sync::CancellationToken;
use tracing::warn;
pub(crate) use failure_class::response_stream_failure;
pub(crate) use failure_class::retry_trigger;
use failure_class::is_server_busy;
use failure_class::is_websocket_upgrade_failure;
use failure_class::network_recovery_eligible;
use failure_class::retry_stream_failure;
use failure_class::should_wait_for_connection_recovery;

const MAX_RESPONSE_STREAM_RETRY_DELAY: Duration = Duration::from_secs(5);
// Capacity needs time to recover, not the subsecond cadence used for a broken
// stream. Keep the provider's retry count and server-supplied deadlines intact.
const INITIAL_CAPACITY_RETRY_DELAY: Duration = Duration::from_secs(5);
// All waits of STREAM_MAX_RETRIES together stay inside RETRY_WAIT_BUDGET.
const MAX_CAPACITY_RETRY_DELAY: Duration = Duration::from_secs(30);
const INITIAL_CONNECTION_RETRY_DELAY: Duration = Duration::from_millis(500);
const MAX_CONNECTION_RETRY_DELAY: Duration = Duration::from_secs(15);
/// Bounds automatic recovery after the first failure, including account waits,
/// for every session source. This is not a timeout on an accepted, potentially
/// long-running generation.
const RETRY_WAIT_BUDGET: Duration = Duration::from_secs(120);
const RETRY_BUDGET_ERROR_CODE: &str = "retry_budget_exhausted";
#[derive(Debug, Clone, Copy)]
pub(crate) enum ResponsesStreamRequest {
    Sampling,
    RemoteCompactionV2,
}

/// The recovery wait fence belongs to the operation, not an individual
/// stream loop. Compaction can change models or formats within one operation.
#[derive(Debug, Default)]
pub(crate) struct ResponsesRecoveryWait(Option<tokio::time::Instant>);

impl ResponsesRecoveryWait {
    /// Every session source shares this bound. Non-interactive callers stop
    /// at provider advice beyond it instead of waiting it out; account and
    /// network waits remain interactive-only.
    fn start_or_reuse_deadline(&mut self) -> tokio::time::Instant {
        *self.0.get_or_insert_with(|| {
            tokio::time::Instant::now() + RETRY_WAIT_BUDGET
        })
    }
}

/// What is known about a request whose outcome stayed unknown.
pub(crate) struct UnknownOutcome {
    /// None when the send failed before a stream could name its attempt.
    pub(crate) source: Option<ResponseAttemptIdentity>,
    pub(crate) trigger: RetryTrigger,
    pub(crate) http_status: Option<u16>,
    /// None when the provider reported an error instead of losing the stream.
    pub(crate) failure: Option<RetryStreamFailure>,
}

/// Retry bookkeeping for one Responses stream loop.
///
/// Connection failures and safe request retries have separate budgets. All
/// automatic recovery shares the same elapsed wait budget.
#[derive(Debug)]
pub(crate) struct ResponsesStreamRetryState<'a> {
    configured_retries: Option<u64>,
    attempts_started: u64,
    retries: u64,
    connection_retries: u64,
    connection_retry_delay: Duration,
    recovery_wait: &'a mut ResponsesRecoveryWait,
    account_wait_started: bool,
    repaired_explicit_rejection: bool,
    failed_sampling_source: Option<ResponseAttemptIdentity>,
}

impl<'a> ResponsesStreamRetryState<'a> {
    pub(crate) fn new(max_retries: u64, recovery_wait: &'a mut ResponsesRecoveryWait) -> Self {
        Self {
            configured_retries: Some(max_retries),
            attempts_started: 0,
            retries: 0,
            connection_retries: 0,
            connection_retry_delay: INITIAL_CONNECTION_RETRY_DELAY,
            recovery_wait,
            account_wait_started: false,
            repaired_explicit_rejection: false,
            failed_sampling_source: None,
        }
    }

    pub(crate) fn begin_attempt(&mut self, turn: &TurnContext, request: ResponsesStreamRequest) {
        self.failed_sampling_source = None;
        self.attempts_started = self.attempts_started.saturating_add(1);
        self.emit_budget(turn, request);
    }

    /// The generation after a lost one gets its own recovery budget, as the next request
    /// of the turn would. The caller bounds how often that happens.
    pub(crate) fn begin_new_generation(&mut self) {
        *self.recovery_wait = ResponsesRecoveryWait::default();
        self.retries = 0;
        self.connection_retries = 0;
        self.connection_retry_delay = INITIAL_CONNECTION_RETRY_DELAY;
        self.account_wait_started = false;
        self.repaired_explicit_rejection = false;
    }

    pub(crate) fn set_failed_sampling_source(&mut self, source: Option<ResponseAttemptIdentity>) {
        self.failed_sampling_source = source;
    }

    /// Every error that tells clients the outcome is unknown, whatever caused it.
    /// Only a stopped replay retains its failed stream's identity. Never
    /// attribute an error to the most recent dispatch on this turn.
    pub(crate) fn unknown_outcome(&self, error: &CodexErr) -> Option<UnknownOutcome> {
        error.is_outcome_unknown().then(|| UnknownOutcome {
            source: self.failed_sampling_source.clone(),
            trigger: retry_trigger(error),
            http_status: error.http_status_code_value(),
            failure: retry_stream_failure(error),
        })
    }

    fn budget(&self, turn: &TurnContext) -> serde_json::Value {
        let source = &turn.session_source;
        let retry_limit = self.configured_retries.map_or_else(
            || serde_json::json!({"kind": "unknown"}),
            |limit| serde_json::json!({"kind": "finite", "value": limit}),
        );
        let deadline = serde_json::json!({"kind": "finite", "limit_ms": RETRY_WAIT_BUDGET.as_millis(),
            "state": if self.recovery_wait.0.is_some() { "running" } else { "not_started" },
            "remaining_ms": self.recovery_wait.0.map(|deadline|
                deadline.saturating_duration_since(tokio::time::Instant::now()).as_millis())});
        serde_json::json!({
            "version": 1, "owner": "responses_stream", "agent_attempts": "unknown",
            // Repairs/account recovery do not all spend the replay counter.
            // There is no single configured total-attempt cap to invent here.
            "total_attempt_limit": {"kind": "unknown"},
            "attempts_started": self.attempts_started,
            "generation_replay": {"retry_limit": retry_limit,
                "retries_reserved": self.retries,
                "retries_remaining": self.configured_retries.map(|limit| limit.saturating_sub(self.retries))},
            "bounded_connection_recovery": {"retry_limit": retry_limit,
                "retries_reserved": self.connection_retries,
                "retries_remaining": self.configured_retries.map(|limit| limit.saturating_sub(self.connection_retries))},
            "network_recovery": {"retry_limit": if network_recovery_eligible(source) {
                "unlimited"
            } else { "not_applicable" }, "shares_connection_counter": true},
            "websocket_repair_used": self.repaired_explicit_rejection,
            "deadline": deadline,
            "transport_attempts": "owned_separately_by_transport_retry_loop",
        })
    }

    fn emit_budget(&self, turn: &TurnContext, request: ResponsesStreamRequest) {
        let budget = self.budget(turn);
        tracing::info!(event.name = "codex.retry_budget", turn_id = %turn.sub_id,
            ?request, retry_budget_json = %budget, "Responses retry owner budget");
    }

    fn visible_budget(&self, turn: &TurnContext) -> String {
        format!(" Retry owner budget: {}", self.budget(turn))
    }

    /// Check before another attempt, without starting a timer for the initial request.
    pub(crate) fn check_retry_budget(
        &self,
        cancellation_token: &CancellationToken,
    ) -> Result<(), CodexErr> {
        if cancellation_token.is_cancelled() {
            return Err(CodexErr::TurnAborted);
        }
        if let Some(deadline) = self.recovery_wait.0 {
            check_retry_wait_budget(deadline, None)?;
        }
        Ok(())
    }
}

/// Handles a retryable stream error and returns `Ok(())` when the caller should
/// retry the request loop.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_retryable_response_stream_error(
    retry_state: &mut ResponsesStreamRetryState<'_>,
    max_retries: u64,
    err: CodexErr,
    client_session: &mut ModelClientSession,
    sess: &Session,
    turn_context: &TurnContext,
    request: ResponsesStreamRequest,
    cancellation_token: &CancellationToken,
) -> Result<(), CodexErr> {
    // Cancellation must win before another recovery action is reserved.
    if cancellation_token.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    let preconnect_failed = client_session.take_preconnect_failure_credit();
    // Local tool custody cannot establish whether a dispatched generation
    // ran or was billed. Only the transport/provider can clear that uncertainty.
    let err = response_stream_failure(err, client_session.request_may_have_been_dispatched());
    if err.is_outcome_unknown() {
        warn!(
            event.name = "codex.responses_replay_stopped",
            turn_id = %turn_context.sub_id,
            ?request,
            trigger = ?retry_trigger(&err),
            stream_failure = ?retry_stream_failure(&err),
            "response outcome unknown after transport handoff; automatic replay stopped"
        );
        // Do not keep a socket whose previous response did not close cleanly.
        client_session.replace_websocket_for_recovery();
    }
    if !err.is_retryable() {
        return Err(err);
    }
    let source = retry_state.failed_sampling_source.take();
    let record_decision = |err: &CodexErr, action, backoff| {
        let timing = &turn_context.turn_timing_state;
        let trigger = retry_trigger(err);
        let status = err.http_status_code_value();
        let stream_failure = retry_stream_failure(err);
        match request {
            ResponsesStreamRequest::Sampling => timing.record_retry_decision_for_source(
                source.as_ref(), trigger, status, stream_failure, action, backoff,
            ),
            // Compaction has separate stream consumers and does not supply this receipt.
            ResponsesStreamRequest::RemoteCompactionV2 =>
                timing.record_retry_decision_with_stream_failure(
                    trigger, status, stream_failure, action, backoff,
                ),
        }
    };
    let retry_after = err.retry_after();
    let server_busy = is_server_busy(&err);
    if server_busy {
        // A capacity rejection can leave the socket open and its sticky routing
        // token pointing at the rejecting backend. Retire both, including on
        // the final attempt, without changing the retry budget or server delay.
        client_session.replace_websocket_for_recovery();
    }

    let wait_deadline = retry_state.recovery_wait.start_or_reuse_deadline();
    retry_state.configured_retries = Some(max_retries);
    retry_state.emit_budget(turn_context, request);
    check_retry_wait_budget(wait_deadline, retry_after.map(RetryAfter::deadline))?;

    if let CodexErr::WebsocketRejected { reason, .. } = &err {
        if retry_state.repaired_explicit_rejection {
            return Err(err);
        }
        retry_state.repaired_explicit_rejection = true;
        record_decision(&err, RetryAction::WebsocketRepair,
            Some(retry_after.map_or(Duration::ZERO, codex_http_client::RetryAfter::remaining_delay)));
        // This rejection proves the current generation was not accepted.
        // Reconnect and send full input, preserving affinity only for eviction.
        if *reason == WebsocketRecoveryReason::PreviousResponseNotFound {
            client_session.replace_websocket_after_predecessor_eviction();
        } else {
            client_session.replace_websocket_for_recovery();
        }
        retry_state.emit_budget(turn_context, request);
        if let Some(advice) = retry_after {
            wait_for_response_retry_deadline(
                advice.deadline(),
                wait_deadline,
                true,
                sess,
                turn_context,
                cancellation_token,
            )
            .await?;
        }
        return retry_state.check_retry_budget(cancellation_token);
    }

    let wait_for_connection_recovery =
        should_wait_for_connection_recovery(&err, &turn_context.session_source);
    let pre_dispatch_connection_failure = matches!(err, CodexErr::ConnectionFailed(_))
        || is_websocket_upgrade_failure(&err);
    // A matching failed speculative dial already spent a connection attempt.
    if preconnect_failed && max_retries > 0 && pre_dispatch_connection_failure {
        retry_state.connection_retries = retry_state.connection_retries.saturating_add(1);
    }

    if wait_for_connection_recovery {
        let nominal_retry_delay = retry_state.connection_retry_delay;
        let retry_delay =
            codex_http_client::capped_backoff(nominal_retry_delay, 1, MAX_CONNECTION_RETRY_DELAY);
        record_decision(&err, RetryAction::NetworkRecovery, Some(retry_delay));
        retry_state.connection_retries = retry_state.connection_retries.saturating_add(1);
        retry_state.emit_budget(turn_context, request);
        warn!(
            turn_id = %turn_context.sub_id,
            ?request,
            connection_retries = retry_state.connection_retries,
            ?retry_delay,
            error = ?retry_trigger(&err),
            "stream connection failed; waiting for the network to recover"
        );
        // A lost connection does not burn the provider attempt count, but the shared
        // interactive deadline prevents an outage from keeping this request alive forever.
        let retry_at = tokio::time::Instant::now() + retry_delay;
        send_retry_notice_until(
            sess.notify_stream_error(
                turn_context,
                format!(
                    "Reconnecting... waiting for network (attempt {}, next retry in {retry_delay:.1?}){}",
                    retry_state.connection_retries,
                    retry_state.visible_budget(turn_context),
                ),
                err,
            ),
            retry_at.min(wait_deadline),
            cancellation_token,
        )
        .await?;
        wait_for_response_retry_deadline(
            retry_at,
            wait_deadline,
            false,
            sess,
            turn_context,
            cancellation_token,
        )
        .await?;
        retry_state.connection_retry_delay = next_connection_retry_delay(nominal_retry_delay);
        return Ok(());
    }

    // Failed connections and upgrades never dispatched response.create and
    // use only the connection retry budget.
    let retries = if pre_dispatch_connection_failure {
        &mut retry_state.connection_retries
    } else {
        &mut retry_state.retries
    };
    if *retries < max_retries {
        *retries += 1;
        let retry_count = *retries;
        retry_state.emit_budget(turn_context, request);
        let local_delay = response_stream_retry_delay(server_busy, retry_count);
        let (retry_at, delay) = response_replay_deadline(local_delay, retry_after, wait_deadline);
        let action = if pre_dispatch_connection_failure {
            RetryAction::Reconnect
        } else {
            RetryAction::Replay
        };
        record_decision(&err, action, Some(delay));
        log_retry(request, turn_context, &err, retry_count, max_retries, delay);

        // Surface retry information from the first attempt so a reconnect never looks frozen.
        let status = if server_busy {
            "Server is busy; retrying"
        } else {
            "Reconnecting"
        };
        send_retry_notice_until(
            sess.notify_stream_error(
                turn_context,
                format!("{status}... {retry_count}/{max_retries} (next retry in {delay:.1?}){}",
                    retry_state.visible_budget(turn_context)),
                err,
            ),
            retry_at,
            cancellation_token,
        )
        .await?;
        wait_for_response_retry_deadline(
            retry_at,
            wait_deadline,
            retry_after.is_some(),
            sess,
            turn_context,
            cancellation_token,
        )
        .await?;
        return Ok(());
    }

    retry_state.emit_budget(turn_context, request);
    Err(err)
}

fn next_connection_retry_delay(delay: Duration) -> Duration {
    delay.saturating_mul(2).min(MAX_CONNECTION_RETRY_DELAY)
}

pub(crate) use codex_model_client::account_identity::AccountChangeIdentity;

fn retry_wait_budget_error(reason: &str) -> CodexErr {
    CodexErr::ProviderFailure {
        code: Some(RETRY_BUDGET_ERROR_CODE.to_string()),
        message: format!(
            "{reason} Automatic recovery is limited to {} seconds per model request. The selected model has not changed. Retry this model later, or select a different model manually.",
            RETRY_WAIT_BUDGET.as_secs(),
        ),
    }
}

fn check_retry_wait_budget(
    wait_deadline: tokio::time::Instant,
    provider_deadline: Option<tokio::time::Instant>,
) -> Result<(), CodexErr> {
    let now = tokio::time::Instant::now();
    if now >= wait_deadline {
        return Err(retry_wait_budget_error("Automatic retry waiting budget exhausted."));
    }
    if let Some(retry_at) = provider_deadline && retry_at > wait_deadline {
        let seconds = retry_at.saturating_duration_since(now).as_millis().div_ceil(1000);
        return Err(retry_wait_budget_error(&format!(
            "The provider requires waiting at least {seconds} seconds before retrying this model. Automatic retry stopped instead of retrying before that deadline."
        )));
    }
    Ok(())
}

async fn wait_for_response_retry_deadline(
    retry_at: tokio::time::Instant,
    wait_deadline: tokio::time::Instant,
    provider_directed: bool,
    sess: &Session,
    turn_context: &TurnContext,
    cancellation_token: &CancellationToken,
) -> Result<(), CodexErr> {
    if cancellation_token.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    check_retry_wait_budget(wait_deadline, provider_directed.then_some(retry_at))?;
    let delay = retry_at.saturating_duration_since(tokio::time::Instant::now());
    let deadline = retry_at.min(wait_deadline);
    if provider_directed && delay > MAX_CONNECTION_RETRY_DELAY {
        let seconds = delay.as_millis().div_ceil(1000);
        send_retry_notice_until(
            sess.send_event(
                turn_context,
                EventMsg::Warning(WarningEvent {
                    message: format!(
                        "Provider-directed retry wait: {seconds} seconds before retrying the current model. Cancel the turn to stop waiting; to use another model, cancel and select it manually. The harness will not switch models automatically."
                    ),
                }),
            ),
            deadline,
            cancellation_token,
        )
        .await?;
    }
    let _retry_timing_guard = turn_context.turn_timing_state.begin_retry_backoff();
    wait_for_retry_deadline(deadline, cancellation_token).await?;
    if cancellation_token.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    check_retry_wait_budget(wait_deadline, None)
}

/// Retry notices use the normal event path until recovery must move on.
async fn send_retry_notice_until(
    notice: impl std::future::Future<Output = ()>,
    cutoff: tokio::time::Instant,
    cancellation_token: &CancellationToken,
) -> Result<(), CodexErr> {
    tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => Err(CodexErr::TurnAborted),
        () = notice => Ok(()),
        // Poll the notice once even when retry is immediate, but do not hold
        // retry admission if it cannot be delivered now.
        _ = async {
            if cutoff > tokio::time::Instant::now() {
                tokio::time::sleep_until(cutoff).await;
            }
        } => Ok(()),
    }
}

async fn wait_for_retry_deadline(
    deadline: tokio::time::Instant,
    cancellation_token: &CancellationToken,
) -> Result<(), CodexErr> {
    tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => Err(CodexErr::TurnAborted),
        _ = tokio::time::sleep_until(deadline) => Ok(()),
    }
}

fn response_replay_deadline(
    local_delay: Duration,
    retry_after: Option<RetryAfter>,
    wait_limit: tokio::time::Instant,
) -> (tokio::time::Instant, Duration) {
    let now = tokio::time::Instant::now();
    let retry_at = codex_http_client::paced_retry_deadline(
        now,
        local_delay,
        retry_after.map(RetryAfter::deadline),
        Some(wait_limit),
    );
    // The provider floor was checked separately before this path. If only
    // local pacing exhausts the window, stop at the local budget rather than
    // attributing the longer wait to the provider.
    let retry_at = retry_at.min(wait_limit);
    (retry_at, retry_at.saturating_duration_since(now))
}

fn response_stream_retry_delay(server_busy: bool, retry_count: u64) -> Duration {
    if server_busy {
        // Reuse shared jitter so simultaneous agents do not retry in lockstep
        // after a proven capacity rejection.
        return codex_http_client::capped_backoff(
            INITIAL_CAPACITY_RETRY_DELAY,
            retry_count,
            MAX_CAPACITY_RETRY_DELAY,
        );
    }
    backoff_with_cap(retry_count, MAX_RESPONSE_STREAM_RETRY_DELAY)
}

fn log_retry(
    request: ResponsesStreamRequest,
    turn_context: &TurnContext,
    err: &CodexErr,
    retries: u64,
    max_retries: u64,
    delay: Duration,
) {
    match request {
        ResponsesStreamRequest::Sampling => {
            warn!(
                turn_id = %turn_context.sub_id,
                sampling_error = ?retry_trigger(err),
                "stream disconnected - retrying sampling request ({retries}/{max_retries} in {delay:?})...",
            );
        }
        ResponsesStreamRequest::RemoteCompactionV2 => {
            warn!(
                turn_id = %turn_context.sub_id,
                retries,
                max_retries,
                compact_error = ?retry_trigger(err),
                "remote compaction v2 stream failed; retrying request after delay"
            );
        }
    }
}
