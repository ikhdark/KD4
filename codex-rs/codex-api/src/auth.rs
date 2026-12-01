use codex_client::Request;
use codex_client::TransportError;
use http::HeaderMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// Error returned while applying authentication to an outbound request.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("request auth build error: {0}")]
    Build(String),
    #[error("transient auth error: {0}")]
    Transient(String),
}

impl From<AuthError> for TransportError {
    fn from(error: AuthError) -> Self {
        match error {
            AuthError::Build(message) => TransportError::Build(message),
            AuthError::Transient(message) => TransportError::PreDispatch(message),
        }
    }
}

/// Applies authentication to API requests.
///
/// Header-only providers can implement `add_auth_headers`; providers that sign
/// complete requests can override `apply_auth`.
pub trait AuthProvider: Send + Sync {
    /// Validate retained account-scoped metadata without minting request headers.
    /// Immutable providers have no mutable scope to invalidate.
    fn validate_auth_scope(&self) -> Result<(), AuthError> {
        Ok(())
    }

    /// Opaque managed-auth revision used by this request's last header projection.
    /// Recovery callers must use a request-local provider, never a shared recorder.
    fn auth_recovery_revision(&self) -> Option<u64> {
        None
    }

    /// Final request-local admission, rechecked after transport preparation.
    fn dispatch_guard(&self) -> Option<Arc<dyn codex_client::RequestDispatchGuard>> {
        None
    }

    /// Stable, nonsecret connection ownership for timestamped handshake credentials.
    /// Ordinary bearer providers retain full-header fingerprinting.
    fn connection_identity(&self) -> Option<Vec<u8>> {
        None
    }

    /// Project auth headers for a connection-reuse fingerprint, never for dispatch.
    /// Providers with a stable connection identity can omit ephemeral credentials.
    fn try_add_connection_fingerprint_headers(
        &self,
        headers: &mut HeaderMap,
    ) -> Result<(), AuthError> {
        self.try_add_auth_headers(headers)
    }

    /// Adds any auth headers that are available without request body access.
    ///
    /// Implementations should be cheap and non-blocking. This method is also
    /// used by telemetry and non-HTTP request paths.
    fn add_auth_headers(&self, headers: &mut HeaderMap);

    /// Nonsecret metadata for headers available from this provider snapshot.
    /// Expensive header providers may override this without minting credentials.
    /// This does not attest to the later dispatched request.
    fn auth_header_telemetry(&self) -> AuthHeaderTelemetry {
        let mut headers = HeaderMap::new();
        self.add_auth_headers(&mut headers);
        let name = headers.contains_key(http::header::AUTHORIZATION)
            .then_some("authorization");
        AuthHeaderTelemetry { attached: name.is_some(), name }
    }

    /// Adds headers for dispatch, rejecting unavailable or malformed credentials.
    /// Telemetry may still use the infallible projection above.
    fn try_add_auth_headers(&self, headers: &mut HeaderMap) -> Result<(), AuthError> {
        self.add_auth_headers(headers);
        Ok(())
    }

    /// Returns any auth headers that are available without request body access.
    fn to_auth_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        self.add_auth_headers(&mut headers);
        headers
    }

    /// Applies auth to a complete outbound request and returns the request to send.
    ///
    /// The input `request` is moved into this method. Implementations may mutate
    /// the owned request, or replace it entirely, before returning.
    ///
    /// Header-only auth providers can rely on the default implementation.
    /// Request-signing providers can override this to inspect the final URL,
    /// headers, and body bytes before the transport sends the request.
    ///
    /// Callers must always use the returned request as authoritative.
    /// If this returns [`AuthError`], the request should not be sent.
    fn apply_auth(&self, request: Request) -> AuthProviderFuture<'_> {
        Box::pin(async move {
            let mut request = request;
            self.try_add_auth_headers(&mut request.headers)?;
            Ok(request)
        })
    }
}

pub type AuthProviderFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Request, AuthError>> + Send + 'a>>;

/// Shared auth handle passed through API clients.
pub type SharedAuthProvider = Arc<dyn AuthProvider>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentIdentityTelemetry {
    pub agent_id: String,
    pub task_id: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AuthHeaderTelemetry {
    pub attached: bool,
    pub name: Option<&'static str>,
}

/// Reports nonsecret metadata for the provider's header-only projection.
/// This does not attest to authentication on the sent request: `apply_auth` may
/// attach credentials later or replace the request entirely.
pub fn auth_header_telemetry(auth: &dyn AuthProvider) -> AuthHeaderTelemetry {
    auth.auth_header_telemetry()
}
