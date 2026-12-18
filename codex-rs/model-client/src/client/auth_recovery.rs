//! Credential recovery and follow-up telemetry shared by WebSocket preconnect and dispatch.

use codex_api::ApiError;
use codex_api::AuthProvider;
use codex_api::SharedAuthProvider;
use codex_api::TransportError;
use codex_api::auth_header_telemetry;
use codex_api::map_api_error;
use codex_feedback::emit_feedback_auth_recovery_tags;
use codex_login::CodexAuth;
use codex_login::RefreshTokenError;
use codex_login::UnauthorizedRecovery;
use codex_otel::SessionTelemetry;
use codex_protocol::auth::AuthMode;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_response_debug_context::extract_response_debug_context;
use codex_turn_timing::TurnTimingState;

use crate::client_common::ResponseAttemptIdentity;

/// Handles a 401 response by optionally refreshing ChatGPT tokens once.
///
/// When refresh succeeds, the caller should retry the API call; otherwise
/// the mapped `CodexErr` is returned to the caller.
#[derive(Clone, Copy, Debug)]
pub(super) struct UnauthorizedRecoveryExecution {
    mode: &'static str,
    phase: &'static str,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct PendingUnauthorizedRetry {
    retry_after_unauthorized: bool,
    recovery_mode: Option<&'static str>,
    recovery_phase: Option<&'static str>,
}

impl PendingUnauthorizedRetry {
    pub(super) fn from_recovery(recovery: UnauthorizedRecoveryExecution) -> Self {
        Self {
            retry_after_unauthorized: true,
            recovery_mode: Some(recovery.mode),
            recovery_phase: Some(recovery.phase),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct AuthRequestTelemetryContext {
    pub(super) auth_mode: Option<&'static str>,
    pub(super) auth_header_attached: bool,
    pub(super) auth_header_name: Option<&'static str>,
    pub(super) retry_after_unauthorized: bool,
    pub(super) recovery_mode: Option<&'static str>,
    pub(super) recovery_phase: Option<&'static str>,
}

impl AuthRequestTelemetryContext {
    pub(super) fn new(
        auth_mode: Option<AuthMode>,
        api_auth: &dyn AuthProvider,
        retry: PendingUnauthorizedRetry,
    ) -> Self {
        let auth_telemetry = auth_header_telemetry(api_auth);
        Self {
            auth_mode: auth_mode.map(|_| "Chatgpt"),
            auth_header_attached: auth_telemetry.attached,
            auth_header_name: auth_telemetry.name,
            retry_after_unauthorized: retry.retry_after_unauthorized,
            recovery_mode: retry.recovery_mode,
            recovery_phase: retry.recovery_phase,
        }
    }
}


/// True when a transport error is a missing/expired credential that the
/// one-shot token refresh in [`handle_unauthorized`] can fix.
///
/// Covers 401 and the backend's 400 spelling of the same condition. A bearer
/// that is absent or expired is sometimes reported as HTTP 400 "Missing bearer
/// or basic authentication in header", which `map_api_error` turns into a
/// non-retryable `InvalidRequest`; the turn then died with no refresh ever
/// attempted. The 400 case is gated on an explicit authorization signal — the
/// `x-openai-authorization-error` header, or that exact body sentence — so an
/// ordinary malformed request still fails fast instead of burning a refresh.
pub(super) fn is_recoverable_authentication_failure(transport: &TransportError) -> bool {
    let TransportError::Http {
        status,
        headers,
        body,
        ..
    } = transport
    else {
        return false;
    };
    codex_api::is_http_authentication_failure(*status, headers.as_ref(), body.as_deref())
}

pub(super) async fn handle_unauthorized(
    transport: TransportError,
    auth_recovery: &mut Option<UnauthorizedRecovery>,
    request_auth: &SharedAuthProvider,
    rejected_auth: Option<&CodexAuth>,
    session_telemetry: &SessionTelemetry,
    retry_diagnostics: Option<(&TurnTimingState, Option<&ResponseAttemptIdentity>)>,
) -> Result<UnauthorizedRecoveryExecution> {
    let debug = extract_response_debug_context(&transport);
    let mut retry_diagnostics = retry_diagnostics;
    while let Some(recovery) = auth_recovery.as_mut().filter(|recovery| recovery.has_next()) {
        if let Some((timing, source)) = retry_diagnostics.take() {
            timing.record_retry_decision_for_source(
                source,
                codex_turn_timing::retries::RetryTrigger::Authentication,
                match &transport { TransportError::Http { status, .. } => Some(status.as_u16()), _ => None },
                None,
                codex_turn_timing::retries::RetryAction::AuthRecovery,
                None,
            );
        }
        let mode = recovery.mode_name();
        let phase = recovery.step_name();
        let result = match request_auth.auth_recovery_revision() {
            Some(revision) => recovery.next_with_auth_revision(revision, rejected_auth).await,
            None => match rejected_auth {
                Some(auth) => recovery.next_with_auth(auth).await,
                None => recovery.next().await,
            },
        };
        return match result {
            Ok(step_result) => {
                session_telemetry.record_auth_recovery(
                    mode,
                    phase,
                    "recovery_succeeded",
                    debug.request_id.as_deref(),
                    debug.cf_ray.as_deref(),
                    debug.auth_error.as_deref(),
                    debug.auth_error_code.as_deref(),
                    /*recovery_reason*/ None,
                    step_result.auth_state_changed(),
                );
                emit_feedback_auth_recovery_tags(
                    mode,
                    phase,
                    "recovery_succeeded",
                    debug.request_id.as_deref(),
                    debug.cf_ray.as_deref(),
                    debug.auth_error.as_deref(),
                    debug.auth_error_code.as_deref(),
                );
                // A no-op reload has advanced recovery to refresh but has
                // not made the rejected credentials worth sending again.
                if step_result.auth_state_changed() == Some(false) && recovery.has_next() {
                    continue;
                }
                Ok(UnauthorizedRecoveryExecution { mode, phase })
            }
            Err(RefreshTokenError::Permanent(failed)) => {
                session_telemetry.record_auth_recovery(
                    mode,
                    phase,
                    "recovery_failed_permanent",
                    debug.request_id.as_deref(),
                    debug.cf_ray.as_deref(),
                    debug.auth_error.as_deref(),
                    debug.auth_error_code.as_deref(),
                    /*recovery_reason*/ None,
                    /*auth_state_changed*/ None,
                );
                emit_feedback_auth_recovery_tags(
                    mode,
                    phase,
                    "recovery_failed_permanent",
                    debug.request_id.as_deref(),
                    debug.cf_ray.as_deref(),
                    debug.auth_error.as_deref(),
                    debug.auth_error_code.as_deref(),
                );
                Err(CodexErr::RefreshTokenFailed(failed))
            }
            Err(RefreshTokenError::Transient(other)) => {
                session_telemetry.record_auth_recovery(
                    mode,
                    phase,
                    "recovery_failed_transient",
                    debug.request_id.as_deref(),
                    debug.cf_ray.as_deref(),
                    debug.auth_error.as_deref(),
                    debug.auth_error_code.as_deref(),
                    /*recovery_reason*/ None,
                    /*auth_state_changed*/ None,
                );
                emit_feedback_auth_recovery_tags(
                    mode,
                    phase,
                    "recovery_failed_transient",
                    debug.request_id.as_deref(),
                    debug.cf_ray.as_deref(),
                    debug.auth_error.as_deref(),
                    debug.auth_error_code.as_deref(),
                );
                Err(CodexErr::Io(other))
            }
        };
    }

    let (mode, phase, recovery_reason) = match auth_recovery.as_ref() {
        Some(recovery) => (
            recovery.mode_name(),
            recovery.step_name(),
            Some(recovery.unavailable_reason()),
        ),
        None => ("none", "none", Some("auth_manager_missing")),
    };
    session_telemetry.record_auth_recovery(
        mode,
        phase,
        "recovery_not_run",
        debug.request_id.as_deref(),
        debug.cf_ray.as_deref(),
        debug.auth_error.as_deref(),
        debug.auth_error_code.as_deref(),
        recovery_reason,
        /*auth_state_changed*/ None,
    );
    emit_feedback_auth_recovery_tags(
        mode,
        phase,
        "recovery_not_run",
        debug.request_id.as_deref(),
        debug.cf_ray.as_deref(),
        debug.auth_error.as_deref(),
        debug.auth_error_code.as_deref(),
    );

    Err(map_api_error(ApiError::Transport(transport)))
}
