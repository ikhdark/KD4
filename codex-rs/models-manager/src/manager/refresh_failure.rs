//! Scope-bound discovery cooldown and typed error replay.

use super::CatalogScope;
use codex_http_client::HttpClientFactory;
use codex_protocol::error::CodexErr;
use std::time::Duration;
use tokio::time::Instant;

const MODEL_REFRESH_FAILURE_COOLDOWN: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub(super) struct ModelsRefreshFailure {
    scope: CatalogScope,
    request_etag: Option<String>,
    http_client_factory: HttpClientFactory,
    retry_at: Instant,
    error: Option<CodexErr>,
}

impl ModelsRefreshFailure {
    pub(super) fn new(
        scope: CatalogScope,
        request_etag: Option<String>,
        http_client_factory: &HttpClientFactory,
        error: &CodexErr,
    ) -> Self {
        Self {
            scope,
            request_etag,
            http_client_factory: http_client_factory.clone(),
            retry_at: Instant::now() + MODEL_REFRESH_FAILURE_COOLDOWN,
            error: replay_discovery_error(error),
        }
    }

    pub(super) fn replay(
        &self,
        scope: &CatalogScope,
        request_etag: Option<&str>,
        http_client_factory: &HttpClientFactory,
    ) -> Option<CodexErr> {
        if !self.matches(scope, request_etag, http_client_factory) {
            return None;
        }
        self.error.as_ref().and_then(replay_discovery_error)
    }

    fn matches(
        &self,
        scope: &CatalogScope,
        request_etag: Option<&str>,
        http_client_factory: &HttpClientFactory,
    ) -> bool {
        &self.scope == scope
            && self.request_etag.as_deref() == request_etag
            && &self.http_client_factory == http_client_factory
            && Instant::now() < self.retry_at
    }
}

// Rebuild typed catalog errors for cooldown callers and return the original
// error to the caller that performed the request. Unreplayable errors are not
// replaced with fabricated results.
fn replay_discovery_error(error: &CodexErr) -> Option<CodexErr> {
    use codex_protocol::error::ConnectionFailedError;
    use codex_protocol::error::EnvVarError;
    use codex_protocol::error::ResponseStreamFailed;
    use codex_protocol::error::RetryLimitReachedError;
    use codex_protocol::error::UnexpectedResponseError;
    use codex_protocol::error::UsageLimitReachedError;
    let copy_status = |error: &UnexpectedResponseError| UnexpectedResponseError {
        retry_after: error.retry_after,
        status: error.status,
        body: error.body.clone(),
        user_message: error.user_message.clone(),
        url: error.url.clone(),
        cf_ray: error.cf_ray.clone(),
        request_id: error.request_id.clone(),
        identity_authorization_error: error.identity_authorization_error.clone(),
        identity_error_code: error.identity_error_code.clone(),
        refused_before_acceptance: error.refused_before_acceptance,
    };
    Some(match error {
        CodexErr::InvalidRequest(message) => CodexErr::InvalidRequest(message.clone()),
        CodexErr::RequestBuild(message) => CodexErr::RequestBuild(message.clone()),
        CodexErr::UnsupportedOperation(message) => CodexErr::UnsupportedOperation(message.clone()),
        CodexErr::PreDispatchRetryExhausted(message) => {
            CodexErr::PreDispatchRetryExhausted(message.clone())
        }
        CodexErr::ProviderFailure { code, message } => CodexErr::ProviderFailure {
            code: code.clone(),
            message: message.clone(),
        },
        CodexErr::Timeout => CodexErr::Timeout,
        CodexErr::RequestTimeout => CodexErr::RequestTimeout,
        CodexErr::TurnAborted => CodexErr::TurnAborted,
        CodexErr::Interrupted => CodexErr::Interrupted,
        CodexErr::InvalidImageRequest() => CodexErr::InvalidImageRequest(),
        CodexErr::ContextWindowExceeded => CodexErr::ContextWindowExceeded,
        CodexErr::QuotaExceeded => CodexErr::QuotaExceeded,
        CodexErr::UsageNotIncluded => CodexErr::UsageNotIncluded,
        CodexErr::Stream(message, retry_after) => CodexErr::Stream(message.clone(), *retry_after),
        CodexErr::CyberPolicy { message } => CodexErr::CyberPolicy {
            message: message.clone(),
        },
        CodexErr::ServerOverloaded { retry_after } => CodexErr::ServerOverloaded {
            retry_after: *retry_after,
        },
        CodexErr::InternalServerError { retry_after } => CodexErr::InternalServerError {
            retry_after: *retry_after,
        },
        CodexErr::UnexpectedStatus(error) => CodexErr::UnexpectedStatus(copy_status(error)),
        CodexErr::RegionRestricted(error) => CodexErr::RegionRestricted(copy_status(error)),
        CodexErr::ConnectionFailed(error) => CodexErr::ConnectionFailed(ConnectionFailedError {
            status: error.status,
            message: error.message.clone(),
        }),
        CodexErr::ResponseStreamFailed(error) => {
            CodexErr::ResponseStreamFailed(ResponseStreamFailed {
                message: error.message.clone(),
                status: error.status,
                request_id: error.request_id.clone(),
                idle_timeout: error.idle_timeout,
                reconnectable_close: error.reconnectable_close,
                connection_interrupted: error.connection_interrupted,
                close_code: error.close_code,
            })
        }
        CodexErr::RetryLimit(error) => CodexErr::RetryLimit(RetryLimitReachedError {
            retry_after: error.retry_after,
            status: error.status,
            request_id: error.request_id.clone(),
        }),
        CodexErr::UsageLimitReached(error) => CodexErr::UsageLimitReached(UsageLimitReachedError {
            plan_type: error.plan_type.clone(),
            resets_at: error.resets_at,
            rate_limits: error.rate_limits.clone(),
            promo_message: error.promo_message.clone(),
            rate_limit_reached_type: error.rate_limit_reached_type,
        }),
        CodexErr::RefreshTokenFailed(error) => CodexErr::RefreshTokenFailed(error.clone()),
        CodexErr::EnvVar(error) => CodexErr::EnvVar(EnvVarError {
            var: error.var.clone(),
            instructions: error.instructions.clone(),
        }),
        CodexErr::Io(error) => CodexErr::Io(error.raw_os_error().map_or_else(
            || std::io::Error::new(error.kind(), error.to_string()),
            std::io::Error::from_raw_os_error,
        )),
        _ => return None,
    })
}
