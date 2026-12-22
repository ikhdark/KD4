//! Credential recovery and follow-up telemetry shared by WebSocket preconnect and dispatch.

use codex_api::ApiError;
use codex_api::AuthProvider;
use codex_api::SharedAuthProvider;
use codex_api::TransportError;
use codex_api::auth_header_telemetry;
use codex_api::map_api_error;
use codex_login::CodexAuth;
use codex_login::RefreshTokenError;
use codex_login::UnauthorizedRecovery;
use codex_otel::SessionTelemetry;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_response_debug_context::extract_response_debug_context;
use codex_turn_timing::TurnTimingState;

use crate::client_common::ResponseAttemptIdentity;

/// Both the retry and its telemetry originate from a successful recovery step.
#[derive(Clone, Copy, Debug)]
pub(super) struct UnauthorizedRecoveryExecution {
    pub(super) mode: &'static str,
    pub(super) phase: &'static str,
}

enum RecoveryOutcome {
    Succeeded(Option<bool>),
    PermanentFailure,
    TransientFailure,
    NotRun(&'static str),
}

#[derive(Clone, Debug, Default)]
pub(super) struct AuthRequestTelemetryContext {
    pub(super) auth_header_attached: bool,
    pub(super) auth_header_name: Option<&'static str>,
    pub(super) retry: Option<UnauthorizedRecoveryExecution>,
}

impl AuthRequestTelemetryContext {
    pub(super) fn new(
        api_auth: &dyn AuthProvider,
        retry: Option<UnauthorizedRecoveryExecution>,
    ) -> Self {
        let auth_telemetry = auth_header_telemetry(api_auth);
        Self {
            auth_header_attached: auth_telemetry.attached,
            auth_header_name: auth_telemetry.name,
            retry,
        }
    }
}

/// True when a transport error is a missing/expired credential that the
/// one-shot token refresh in [`recover_connection_error`] can fix.
///
/// Covers 401 and the backend's 400 spelling of the same condition. A bearer
/// that is absent or expired is sometimes reported as HTTP 400 "Missing bearer
/// or basic authentication in header", which `map_api_error` turns into a
/// non-retryable `InvalidRequest`; the turn then died with no refresh ever
/// attempted. The 400 case is gated on an explicit authorization signal — the
/// `x-openai-authorization-error` header, or that exact body sentence — so an
/// ordinary malformed request still fails fast instead of burning a refresh.
fn is_recoverable_authentication_failure(transport: &TransportError) -> bool {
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

/// Only return a retry step when this rejected connection can be retried.
pub(super) async fn recover_connection_error(
    error: ApiError,
    auth_recovery: &mut Option<UnauthorizedRecovery>,
    request_auth: &SharedAuthProvider,
    rejected_auth: Option<&CodexAuth>,
    session_telemetry: &SessionTelemetry,
    retry_diagnostics: Option<(&TurnTimingState, Option<&ResponseAttemptIdentity>)>,
) -> Result<UnauthorizedRecoveryExecution> {
    let transport = match error {
        ApiError::Transport(transport) if is_recoverable_authentication_failure(&transport) => transport,
        error => return Err(map_api_error(error)),
    };
    let debug = extract_response_debug_context(&transport);
    let record = |mode: &str, phase: &str, outcome: RecoveryOutcome| {
        let (label, reason, changed) = match outcome {
            RecoveryOutcome::Succeeded(changed) => ("recovery_succeeded", None, changed),
            RecoveryOutcome::PermanentFailure => ("recovery_failed_permanent", None, None),
            RecoveryOutcome::TransientFailure => ("recovery_failed_transient", None, None),
            RecoveryOutcome::NotRun(reason) => ("recovery_not_run", Some(reason), None),
        };
        session_telemetry.record_auth_recovery(
            mode, phase, label,
            debug.request_id.as_deref(),
            debug.cf_ray.as_deref(),
            debug.auth_error.as_deref(),
            debug.auth_error_code.as_deref(),
            reason,
            changed,
        );
    };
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
                record(mode, phase, RecoveryOutcome::Succeeded(step_result.auth_state_changed()));
                // A no-op reload has advanced recovery to refresh but has
                // not made the rejected credentials worth sending again.
                if step_result.auth_state_changed() == Some(false) && recovery.has_next() {
                    continue;
                }
                Ok(UnauthorizedRecoveryExecution { mode, phase })
            }
            Err(RefreshTokenError::Permanent(failed)) => {
                record(mode, phase, RecoveryOutcome::PermanentFailure);
                Err(CodexErr::RefreshTokenFailed(failed))
            }
            Err(RefreshTokenError::Transient(other)) => {
                record(mode, phase, RecoveryOutcome::TransientFailure);
                Err(CodexErr::Io(other))
            }
        };
    }

    let (mode, phase, recovery_reason) = match auth_recovery.as_ref() {
        Some(recovery) => (
            recovery.mode_name(),
            recovery.step_name(),
            recovery.unavailable_reason(),
        ),
        None => ("none", "none", "auth_manager_missing"),
    };
    record(mode, phase, RecoveryOutcome::NotRun(recovery_reason));

    Err(map_api_error(ApiError::Transport(transport)))
}
