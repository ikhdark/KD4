//! Owns waiting for a usage limit to reset, a login or an account switch.

use std::time::Duration;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::turn_timing::retries::RetryAction;
use crate::turn_timing::retries::RetryTrigger;
use codex_protocol::error::CodexErr;
use codex_protocol::error::UsageLimitReachedError;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RateLimitReachedType;
use codex_protocol::protocol::WarningEvent;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::AccountChangeIdentity;
use super::ResponsesStreamRetryState;
use super::RETRY_BUDGET_ERROR_CODE;
use super::SHORT_WAIT_BUDGET;
use super::failure_class::waits_out_outages;
use super::provider_wait;
use super::provider_wait::ProviderWait;

const NO_LOGIN: &str = "No model credentials were loaded while this turn waited for a login. Log in, then send a message to go on.";
/// Bounds the wait when the limit provably cannot reset inside the full bound,
/// so only a human account switch could help. Long enough to catch a switch
/// already under way, short enough not to stall a turn that cannot recover.
const ACCOUNT_SWITCH_ONLY_WAIT: Duration = Duration::from_secs(60);
/// Stored credentials are re-read at this interval while waiting.
const ACCOUNT_CHANGE_RELOAD_INTERVAL: Duration = Duration::from_secs(10);

/// Why a model request waits for the account to change.
pub(crate) enum AccountChangeWait<'a> {
    UsageLimit(
        &'a UsageLimitReachedError,
        Option<&'a AccountChangeIdentity>,
    ),
    MissingCredentials,
}

/// Waits, without spending the stream retry budget, for the provider's
/// credentials to change (a login or account switch) or a usage limit to reset.
///
/// Returns `Ok(true)` when the request should be sent again and `Ok(false)` when
/// the wait does not apply. Account recovery shares the request's elapsed retry
/// budget with transport/capacity recovery; expiry stops automatic recovery.
/// Interactive sessions and the agents they spawn wait, for a reset that is known
/// up to a whole usage window; other sessions fail fast for their callers.
pub(crate) async fn wait_for_account_change(
    reason: AccountChangeWait<'_>,
    retry_state: &mut ResponsesStreamRetryState<'_>,
    sess: &Session,
    turn_context: &TurnContext,
    cancellation_token: &CancellationToken,
) -> Result<bool, CodexErr> {
    if cancellation_token.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    // A scripted model, including a worker, never dispatches to an account.
    if sess.services.offline_tools.is_some() || !waits_out_outages(sess, &turn_context.session_source).await {
        return Ok(false);
    }
    let Some(auth_manager) = turn_context.provider.auth_manager() else {
        return Ok(false);
    };
    // Subscribe before rechecking the predicate: a login between the caller's
    // observation and this subscription is already seen by a new receiver.
    let mut auth_changes = auth_manager.auth_change_receiver();
    let current_account = || {
        auth_manager
            .auth_cached()
            .and_then(|auth| AccountChangeIdentity::from_auth(&auth))
    };
    let failed_account = match &reason {
        AccountChangeWait::UsageLimit(_, account) => account.cloned().or_else(current_account),
        AccountChangeWait::MissingCredentials => None,
    };
    let (trigger, source) = match reason {
        AccountChangeWait::UsageLimit(..) => (
            RetryTrigger::UsageLimit, retry_state.failed_sampling_source.as_ref(),
        ),
        AccountChangeWait::MissingCredentials => (RetryTrigger::MissingCredentials, None),
    };
    turn_context.turn_timing_state.record_retry_decision_for_source(
        source, trigger, None, None, RetryAction::AccountRecovery, None,
    );
    if matches!(reason, AccountChangeWait::MissingCredentials)
        && !turn_context.provider.missing_required_credentials()
    {
        return Ok(true);
    }
    let now = tokio::time::Instant::now();
    let first_wait = !std::mem::replace(&mut retry_state.account_wait_started, true);
    let fence = retry_state.recovery_wait.start_or_reuse(/*waits_out_outages*/ true);
    retry_state.check_retry_budget(cancellation_token)?;
    let account_switched = || current_account().is_some_and(|account| Some(account) != failed_account);
    if matches!(reason, AccountChangeWait::UsageLimit(..))
        && account_switched()
        && !turn_context.provider.missing_required_credentials()
    {
        return Ok(true);
    }
    // A usage limit that resets inside the bound ends the wait at the reset.
    let known_reset_at = match &reason {
        // Time does not refill credits or raise a spend cap.
        AccountChangeWait::UsageLimit(error, _) => error.resets_at.filter(|_| {
            matches!(error.rate_limit_reached_type, None | Some(RateLimitReachedType::RateLimitReached))
        }).map(|resets_at| {
            let delay = (resets_at - chrono::Utc::now())
                .to_std()
                .unwrap_or_default();
            if delay >= ACCOUNT_CHANGE_RELOAD_INTERVAL {
                retry_state.limit_reset_due_since = None;
            } else {
                retry_state.limit_reset_due_since.get_or_insert(now);
            }
            // A due reset is evidence, not an absent timestamp. Only the
            // first wait gets an immediate retry; repeated stale responses
            // retain the logical deadline and a cancellable reload backoff.
            now + if first_wait {
                delay
            } else {
                delay.max(ACCOUNT_CHANGE_RELOAD_INTERVAL)
            }
        }),
        AccountChangeWait::MissingCredentials => None,
    };
    // The provider still refuses although the limit should have been reset.
    if retry_state.limit_reset_due_since
        .is_some_and(|due| now.saturating_duration_since(due) >= SHORT_WAIT_BUDGET)
    {
        return Ok(false);
    }
    let reset_at = known_reset_at.filter(|reset_at| *reset_at < fence.deadline());
    // A reset beyond the bound cannot end this wait, so the full bound would be
    // spent on an account switch alone. Keep a short grace for a switch already
    // in progress instead of blocking the turn for the whole window.
    // Without a known reset nothing says that a longer wait would help either.
    let deadline = reset_at.unwrap_or(fence.deadline().min(now + if known_reset_at.is_some() {
        ACCOUNT_SWITCH_ONLY_WAIT
    } else {
        SHORT_WAIT_BUDGET
    }));
    let Some(remaining) = deadline
        .checked_duration_since(now)
        .filter(|remaining| !remaining.is_zero())
    else {
        return Ok(reset_at.is_some());
    };
    let wait = provider_wait::length(remaining);
    let (subject, message) = match reason {
        AccountChangeWait::UsageLimit(error, _) if reset_at.is_some() => (
            provider_wait::FOR_LIMIT_RESET,
            format!("{error} This turn goes on by itself when the limit resets in {wait}, or after an account switch"),
        ),
        AccountChangeWait::UsageLimit(error, _) => (
            provider_wait::FOR_ACCOUNT,
            format!(
                "{error} Waiting up to {wait} for an account switch before retrying this request{}",
                if known_reset_at.is_some() {
                    " (the reset is further out than this request can wait, so only an account switch would help)"
                } else {
                    ""
                }
            ),
        ),
        AccountChangeWait::MissingCredentials => (
            provider_wait::FOR_LOGIN,
            format!("No model credentials are loaded (logged out or switching accounts). Waiting up to {wait} for a login before sending this request"),
        ),
    };
    let message = format!("{message}; interrupt the turn to stop waiting.");
    ProviderWait::set(turn_context, subject);
    warn!(target: "codex_core::responses_retry", turn_id = %turn_context.sub_id, "{message}");
    let notice = sess.send_event(turn_context, EventMsg::Warning(WarningEvent { message }));
    let _retry_timing_guard = turn_context.turn_timing_state.begin_retry_backoff();
    let account_ready = || {
        !turn_context.provider.missing_required_credentials()
            && (matches!(reason, AccountChangeWait::MissingCredentials) || account_switched())
    };
    let wake_at = deadline;
    let waited_to_the_end = || match reason {
        _ if reset_at.is_some() => Ok(true),
        AccountChangeWait::UsageLimit(..) => Ok(false),
        // Sending without credentials would only end in a less clear refusal.
        AccountChangeWait::MissingCredentials => Err(CodexErr::ProviderFailure {
            code: Some(RETRY_BUDGET_ERROR_CODE.to_string()),
            message: NO_LOGIN.to_string(),
        }),
    };
    let wait_for_account = async {
        let mut reload = tokio::time::interval_at(
            now + ACCOUNT_CHANGE_RELOAD_INTERVAL,
            ACCOUNT_CHANGE_RELOAD_INTERVAL,
        );
        // A late reload already reads current credentials; do not replay missed polls.
        reload.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => return Err(CodexErr::TurnAborted),
                changed = auth_changes.changed() => {
                    if changed.is_err() { return Ok(false); }
                    if account_ready() {
                        return Ok(true);
                    }
                }
                _ = tokio::time::sleep_until(wake_at) => return waited_to_the_end(),

                _ = reload.tick() => {
                    // The source owner enforces external TTL and generation checks.
                    // Keep one refresh alive without masking cancellation, reset or
                    // an account switch published while metadata resolution stalls.
                    let refresh = auth_manager.reload();
                    tokio::pin!(refresh);
                    loop {
                        tokio::select! {
                            biased;
                            _ = cancellation_token.cancelled() => return Err(CodexErr::TurnAborted),
                            _ = tokio::time::sleep_until(wake_at) => return waited_to_the_end(),

                            changed = auth_changes.changed() => {
                                if changed.is_err() { return Ok(false); }
                                if account_ready() {
                                    return Ok(true);
                                }
                            }
                            _ = &mut refresh => break,
                        }
                    }
                }
            }
        }
    };
    wait_with_retry_notice(wait_for_account, notice).await
}



/// An account switch or reset can make the notice obsolete before delivery.
async fn wait_with_retry_notice<T>(
    recovery: impl std::future::Future<Output = T>,
    notice: impl std::future::Future<Output = ()>,
) -> T {
    tokio::pin!(recovery);
    tokio::select! {
        biased;
        result = &mut recovery => result,
        () = notice => recovery.await,
    }
}
