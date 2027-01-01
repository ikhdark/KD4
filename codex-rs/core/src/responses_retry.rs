//! Shared same-transport recovery for Responses requests.

mod account_change;
mod failure_class;
mod provider_wait;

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
use failure_class::retry_stream_failure;
use failure_class::waits_out_outages;
pub(crate) use provider_wait::provider_wait;
use provider_wait::ProviderWait;

const MAX_RESPONSE_STREAM_RETRY_DELAY: Duration = Duration::from_secs(5);
// Capacity needs time to recover, not the subsecond cadence used for a broken
// stream. Keep the provider's retry count and server-supplied deadlines intact.
const INITIAL_CAPACITY_RETRY_DELAY: Duration = Duration::from_secs(5);
// All waits of STREAM_MAX_RETRIES together stay inside SHORT_WAIT_BUDGET.
const MAX_CAPACITY_RETRY_DELAY: Duration = Duration::from_secs(30);
const INITIAL_CONNECTION_RETRY_DELAY: Duration = Duration::from_millis(500);
const MAX_CONNECTION_RETRY_DELAY: Duration = Duration::from_secs(15);
/// Bounds automatic recovery after the first failure, including account waits, where
/// nobody can see the wait and stop it. This is not a timeout on an accepted,
/// potentially long-running generation.
const SHORT_WAIT_BUDGET: Duration = Duration::from_secs(120);
/// The same bound where a person can stop the turn: for an outage, a busy provider or a
/// whole usage window. What is sent again in it was refused or never sent.
const LONG_WAIT_BUDGET: Duration = Duration::from_secs(6 * 60 * 60);
/// Later attempts are announced ever more rarely, because each line stays in the rollout.
const ALWAYS_ANNOUNCED_ATTEMPTS: u64 = 5;
const RETRY_BUDGET_ERROR_CODE: &str = "retry_budget_exhausted";
#[derive(Debug, Clone, Copy)]
pub(crate) enum ResponsesStreamRequest {
    Sampling,
    RemoteCompactionV2,
}

/// How long one operation may go on recovering, counted from its first failure.
#[derive(Clone, Copy, Debug)]
struct WaitFence {
    started: tokio::time::Instant,
    budget: Duration,
}

impl WaitFence {
    fn deadline(self) -> tokio::time::Instant {
        self.started + self.budget
    }

    fn check(self, provider_deadline: Option<tokio::time::Instant>) -> Result<(), CodexErr> {
        let now = tokio::time::Instant::now();
        if now >= self.deadline() {
            return Err(self.exhausted("Automatic retry waiting budget exhausted."));
        }
        if let Some(retry_at) = provider_deadline && retry_at > self.deadline() {
            let wait = provider_wait::length(retry_at.saturating_duration_since(now));
            return Err(self.exhausted(&format!(
                "The provider requires waiting at least {wait} before retrying this model. Automatic retry stopped instead of retrying before that deadline."
            )));
        }
        Ok(())
    }

    fn exhausted(self, reason: &str) -> CodexErr {
        CodexErr::ProviderFailure {
            code: Some(RETRY_BUDGET_ERROR_CODE.to_string()),
            message: format!(
                "{reason} Automatic recovery is limited to {} per model request. The selected model has not changed. Retry this model later, or select a different model manually.",
                provider_wait::length(self.budget),
            ),
        }
    }
}

/// The recovery wait fence belongs to the operation, not an individual
/// stream loop. Compaction can change models or formats within one operation.
#[derive(Debug, Default)]
pub(crate) struct ResponsesRecoveryWait(Option<WaitFence>);

impl ResponsesRecoveryWait {
    fn start_or_reuse(&mut self, waits_out_outages: bool) -> WaitFence {
        *self.0.get_or_insert_with(|| WaitFence {
            started: tokio::time::Instant::now(),
            budget: if waits_out_outages { LONG_WAIT_BUDGET } else { SHORT_WAIT_BUDGET },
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
    /// Since when the announced reset of the usage limit is due.
    limit_reset_due_since: Option<tokio::time::Instant>,
    long_wait_announced: bool,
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
            limit_reset_due_since: None,
            long_wait_announced: false,
            repaired_explicit_rejection: false,
            failed_sampling_source: None,
        }
    }

    pub(crate) fn begin_attempt(&mut self, turn: &TurnContext, request: ResponsesStreamRequest) {
        self.failed_sampling_source = None;
        ProviderWait::clear(turn);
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
        self.limit_reset_due_since = None;
        self.long_wait_announced = false;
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

    fn budget(&self) -> serde_json::Value {
        let fence = self.recovery_wait.0;
        let retry_limit = self.configured_retries.map_or_else(
            || serde_json::json!({"kind": "unknown"}),
            |limit| serde_json::json!({"kind": "finite", "value": limit}),
        );
        let deadline = serde_json::json!({"kind": "finite", "limit_ms": fence.map(|fence| fence.budget.as_millis()),
            "state": if fence.is_some() { "running" } else { "not_started" },
            "remaining_ms": fence.map(|fence|
                fence.deadline().saturating_duration_since(tokio::time::Instant::now()).as_millis())});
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
            "waits_out_outages": fence.map(|fence| fence.budget == LONG_WAIT_BUDGET),
            "websocket_repair_used": self.repaired_explicit_rejection,
            "deadline": deadline,
            "transport_attempts": "owned_separately_by_transport_retry_loop",
        })
    }

    fn emit_budget(&self, turn: &TurnContext, request: ResponsesStreamRequest) {
        let budget = self.budget();
        tracing::info!(event.name = "codex.retry_budget", turn_id = %turn.sub_id,
            ?request, retry_budget_json = %budget, "Responses retry owner budget");
    }

    /// Tells the user once that this is no short hiccup any more.
    async fn note_long_wait(&mut self, sess: &Session, turn: &TurnContext, subject: &'static str, fence: WaitFence) {
        ProviderWait::set(turn, subject);
        let now = tokio::time::Instant::now();
        let waited = now.saturating_duration_since(fence.started);
        if waited >= SHORT_WAIT_BUDGET && !std::mem::replace(&mut self.long_wait_announced, true) {
            let left = fence.deadline().saturating_duration_since(now);
            provider_wait::announce_long_wait(sess, turn, subject, waited, left).await;
        }
    }

    /// Check before another attempt, without starting a timer for the initial request.
    pub(crate) fn check_retry_budget(
        &self,
        cancellation_token: &CancellationToken,
    ) -> Result<(), CodexErr> {
        if cancellation_token.is_cancelled() {
            return Err(CodexErr::TurnAborted);
        }
        if let Some(fence) = self.recovery_wait.0 {
            fence.check(None)?;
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

    let waits_out_outages = waits_out_outages(sess, &turn_context.session_source).await;
    let fence = retry_state.recovery_wait.start_or_reuse(waits_out_outages);
    retry_state.configured_retries = Some(max_retries);
    retry_state.emit_budget(turn_context, request);
    fence.check(retry_after.map(RetryAfter::deadline))?;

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
                fence,
                true,
                sess,
                turn_context,
                cancellation_token,
            )
            .await?;
        }
        return retry_state.check_retry_budget(cancellation_token);
    }

    let pre_dispatch_connection_failure = matches!(err, CodexErr::ConnectionFailed(_))
        || is_websocket_upgrade_failure(&err);
    // A matching failed speculative dial already spent a connection attempt.
    if preconnect_failed && max_retries > 0 && pre_dispatch_connection_failure {
        retry_state.connection_retries = retry_state.connection_retries.saturating_add(1);
    }

    if waits_out_outages && matches!(err, CodexErr::ConnectionFailed(_)) {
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
        // deadline prevents an outage from keeping this request alive forever.
        let retry_at = tokio::time::Instant::now() + retry_delay;
        retry_state.note_long_wait(sess, turn_context, provider_wait::FOR_NETWORK, fence).await;
        // The desktop app reads the attempt from this exact form of the line.
        let attempt = retry_state.connection_retries;
        if is_announced(attempt) {
            send_retry_notice_until(
                sess.notify_stream_error(
                    turn_context,
                    format!("Reconnecting... waiting for network (attempt {attempt}, next retry in {retry_delay:.1?})"),
                    err,
                ),
                retry_at.min(fence.deadline()),
                cancellation_token,
            )
            .await?;
        }
        wait_for_response_retry_deadline(
            retry_at,
            fence,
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
    // A refusal for capacity and a connection that never came about did no work. Where the
    // user can stop the wait, only the elapsed time ends it.
    let waits_out_refusal = waits_out_outages && (server_busy || pre_dispatch_connection_failure);
    if *retries < max_retries || waits_out_refusal {
        *retries += 1;
        let retry_count = *retries;
        retry_state.emit_budget(turn_context, request);
        let local_delay = response_stream_retry_delay(server_busy || retry_count > max_retries, retry_count);
        let (retry_at, delay) = response_replay_deadline(local_delay, retry_after, fence.deadline());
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
        if waits_out_refusal {
            let subject = if server_busy { provider_wait::FOR_CAPACITY } else { provider_wait::FOR_NETWORK };
            retry_state.note_long_wait(sess, turn_context, subject, fence).await;
        }
        if retry_count <= max_retries || is_announced(retry_count) {
            let progress = if retry_count <= max_retries {
                format!("{retry_count}/{max_retries} (next retry in {delay:.1?})")
            } else {
                format!("(attempt {retry_count}, next retry in {delay:.1?})")
            };
            send_retry_notice_until(
                sess.notify_stream_error(turn_context, format!("{status}... {progress}"), err),
                retry_at,
                cancellation_token,
            )
            .await?;
        }
        wait_for_response_retry_deadline(
            retry_at,
            fence,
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

fn is_announced(attempt: u64) -> bool {
    attempt <= ALWAYS_ANNOUNCED_ATTEMPTS || attempt.is_power_of_two()
}
async fn wait_for_response_retry_deadline(
    retry_at: tokio::time::Instant,
    fence: WaitFence,
    provider_directed: bool,
    sess: &Session,
    turn_context: &TurnContext,
    cancellation_token: &CancellationToken,
) -> Result<(), CodexErr> {
    if cancellation_token.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    fence.check(provider_directed.then_some(retry_at))?;
    let delay = retry_at.saturating_duration_since(tokio::time::Instant::now());
    let deadline = retry_at.min(fence.deadline());
    if provider_directed && delay > MAX_CONNECTION_RETRY_DELAY {
        let wait = provider_wait::length(delay);
        send_retry_notice_until(
            sess.send_event(
                turn_context,
                EventMsg::Warning(WarningEvent {
                    message: format!(
                        "Provider-directed retry wait: {wait} before retrying the current model. Cancel the turn to stop waiting; to use another model, cancel and select it manually. The harness will not switch models automatically."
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
    fence.check(None)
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
