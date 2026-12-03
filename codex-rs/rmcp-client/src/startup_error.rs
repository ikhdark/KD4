use anyhow::Error;
use rmcp::service::ClientInitializeError;
use rmcp::transport::auth::AuthError;
use rmcp::transport::streamable_http_client::AuthRequiredError;

/// Returns whether an RMCP client error indicates that authentication is required.
///
/// This applies to startup and service operations, and does not distinguish
/// first-time login from reauthentication.
pub fn is_authentication_required_error(error: &Error) -> bool {
    error.chain().any(requires_authentication)
}

fn requires_authentication(source: &(dyn std::error::Error + 'static)) -> bool {
    // RMCP exposes the boxed transport error through source() in both its
    // startup and service-operation wrappers.
    if source.is::<AuthRequiredError>()
        || matches!(
            source.downcast_ref::<AuthError>(),
            Some(AuthError::AuthorizationRequired | AuthError::TokenExpired)
        )
    {
        return true;
    }

    // RMCP doesn't expose the fallback outcome through source(). The earlier
    // discovery failure is not authoritative once legacy startup was attempted.
    if let Some(ClientInitializeError::LegacyFallbackFailed { fallback, .. }) =
        source.downcast_ref::<ClientInitializeError>()
    {
        let fallback: &(dyn std::error::Error + 'static) = fallback.as_ref();
        return std::iter::successors(Some(fallback), |error| error.source())
            .any(requires_authentication);
    }

    false
}
