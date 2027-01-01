//! Owns what a Responses stream error says about the failed request.

use codex_protocol::error::CodexErr;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use http::StatusCode;

use crate::session::session::Session;
use crate::turn_timing::retries::RetryStreamFailure;
use crate::turn_timing::retries::RetryStreamFailureClass;
use crate::turn_timing::retries::RetryTrigger;

/// Whether a request that was never accepted waits out an outage, a busy provider or the
/// usage limit: in a session whose user can stop the turn, and in the agents below it.
/// Other sessions must fail fast for their callers.
///
/// Covers compaction as well as sampling: compaction shares the sampling
/// transport, so an outage that outlasts its smaller budget would fail the turn
/// even though the next sampling request would wait for the network anyway.
///
/// Post-dispatch silence is not evidence of an offline connection; it never
/// enters this recovery policy.
pub(super) async fn waits_out_outages(sess: &Session, session_source: &SessionSource) -> bool {
    let interactive = |source: &SessionSource| {
        matches!(source, SessionSource::Cli | SessionSource::VSCode | SessionSource::Mcp)
    };
    if !matches!(session_source, SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })) {
        return interactive(session_source);
    }
    match sess.services.agent_control.root_session_for_permissions(sess.thread_id).await {
        Some(root) => interactive(&root.state.lock().await.session_configuration.session_source),
        None => false,
    }
}

/// Keep the original diagnostic while preventing any caller from replaying a
/// request whose outcome is unknown. Only positive before-send or provider
/// rejection evidence can override the model client's conservative send flag.
pub(crate) fn response_stream_failure(err: CodexErr, may_have_dispatched: bool) -> CodexErr {
    // The failure's usage is already accounted; what remains is a refusal without work.
    let err = if err.is_overload_refusal() { err.into_response_error() } else { err };
    if !may_have_dispatched
        || matches!(
            &err,
            CodexErr::TurnAborted
                | CodexErr::Interrupted
                | CodexErr::TerminalResponse { .. }
                | CodexErr::IncompleteResponse(_)
                | CodexErr::ResponseDispatchOutcomeUnknown { .. }
                | CodexErr::WebsocketRejected { .. }
        )
        || matches!(&err, CodexErr::UnexpectedStatus(error) if error.refused_before_acceptance)
        || err.is_overload_refusal()
    {
        return err;
    }
    CodexErr::ResponseDispatchOutcomeUnknown { source: Box::new(err) }
}

/// Only connect_websocket attaches a ws(s) URL to an HTTP status error.
/// Established WebSocket error frames carry no URL; ordinary HTTP failures
/// carry http(s). Preserve that provenance and its Retry-After/diagnostics
/// instead of treating a rejected upgrade as an accepted generation.
pub(super) fn is_websocket_upgrade_failure(err: &CodexErr) -> bool {
    matches!(
        err,
        CodexErr::UnexpectedStatus(error)
            if (error.status.is_server_error() || error.status == StatusCode::TOO_MANY_REQUESTS)
                && error.url.as_deref().is_some_and(|url| {
                    url.starts_with("ws://") || url.starts_with("wss://")
                })
    )
}

pub(super) fn is_server_busy(err: &CodexErr) -> bool {
    matches!(err, CodexErr::ServerOverloaded { .. })
        || matches!(
            err,
            CodexErr::UnexpectedStatus(error)
                if error.status == StatusCode::TOO_MANY_REQUESTS
                    || error.status == StatusCode::SERVICE_UNAVAILABLE
        )
}

/// An allowlist, not a scrubber: arbitrary provider messages and endpoints are
/// never copied into retry diagnostics, even when they contain unrecognized credentials.
pub(crate) fn retry_trigger(err: &CodexErr) -> RetryTrigger {
    match err {
        CodexErr::TerminalResponse { source, .. }
        | CodexErr::ResponseDispatchOutcomeUnknown { source } => retry_trigger(source),
        CodexErr::ConnectionFailed(_) | CodexErr::PreDispatchRetryExhausted(_) => RetryTrigger::Connection,
        CodexErr::UnexpectedStatus(_)
        | CodexErr::RegionRestricted(_)
        | CodexErr::InternalServerError { .. } => RetryTrigger::Http,
        CodexErr::RequestTimeout | CodexErr::Timeout => RetryTrigger::Timeout,
        CodexErr::Stream(..) | CodexErr::ResponseStreamFailed(_) | CodexErr::IncompleteResponse(_) => RetryTrigger::Stream,
        CodexErr::WebsocketRejected { .. } => RetryTrigger::WebsocketRejected,
        CodexErr::ServerOverloaded { .. } => RetryTrigger::Capacity,
        CodexErr::UsageLimitReached(_) => RetryTrigger::UsageLimit,
        CodexErr::RefreshTokenFailed(_) => RetryTrigger::Authentication,
        _ => RetryTrigger::Other,
    }
}

/// Same allowlist property as [`retry_trigger`]: only the classification
/// booleans and the numeric close code are copied, never messages or ids.
pub(super) fn retry_stream_failure(err: &CodexErr) -> Option<RetryStreamFailure> {
    let (class, close_code, reconnectable_close) = match err {
        CodexErr::TerminalResponse { source, .. }
        | CodexErr::ResponseDispatchOutcomeUnknown { source } => return retry_stream_failure(source),
        CodexErr::ResponseStreamFailed(failed) => (
            if failed.idle_timeout {
                RetryStreamFailureClass::IdleTimeout
            } else if failed.close_code.is_some() || failed.reconnectable_close {
                RetryStreamFailureClass::WebsocketClose
            } else {
                RetryStreamFailureClass::Transport
            },
            failed.close_code,
            failed.reconnectable_close,
        ),
        CodexErr::Stream(..) => (RetryStreamFailureClass::StreamError, None, false),
        CodexErr::IncompleteResponse(_) => (RetryStreamFailureClass::IncompleteResponse, None, false),
        _ => return None,
    };
    Some(RetryStreamFailure { class, close_code, reconnectable_close })
}
