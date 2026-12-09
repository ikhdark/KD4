use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use codex_api::AuthProvider;
use codex_api::SharedAuthProvider;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientFactory;
use codex_http_client::HttpResponse;
use codex_http_client::RouteAwareClientPool;
use codex_websocket_client::WebSocketConnection;
use futures::FutureExt;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use http::StatusCode;
use serde::Deserialize;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tracing::debug;
use tracing::info;
use tracing::warn;

use codex_utils_rustls_provider::ensure_rustls_crypto_provider;

use crate::EnvironmentRegistryConnectRequest;
use crate::EnvironmentRegistryConnectResponse;
use crate::EnvironmentRegistryHarnessKeyValidationRequest;
use crate::EnvironmentRegistryHarnessKeyValidationResponse;
use crate::EnvironmentRegistryRegistrationRequest;
use crate::EnvironmentRegistryRegistrationResponse;
use crate::ExecServerError;
use crate::ExecServerRuntimePaths;
use crate::ExecServerTelemetry;
use crate::NoiseChannelIdentity;
use crate::NoiseChannelPublicKey;
use crate::NoiseRendezvousConnectBundle;
use crate::NoiseRendezvousConnectProvider;
use crate::client_api::DEFAULT_REMOTE_EXEC_SERVER_CONNECT_TIMEOUT;
use crate::client_transport::routed_websocket_connector;
use crate::noise_relay::noise_relay_websocket_config;
use crate::relay::HarnessKeyValidator;
use crate::relay::RendezvousDisconnectReason;
use crate::relay::run_multiplexed_environment;
use crate::server::ConnectionProcessor;
use crate::trace_context::current_trace_context_headers;

const ERROR_BODY_PREVIEW_BYTES: usize = 4096;
// The registry sends only control-plane metadata (including a signed URL and
// authorization). Leave room for their encodings while bounding decoded JSON.
const MAX_REGISTRY_RESPONSE_BYTES: usize = 256 * 1024;
const NOISE_RELAY_SECURITY_PROFILE: &str = "noise_hybrid_ik_v1";
const STABLE_RENDEZVOUS_SESSION: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct EnvironmentRegistryClient {
    base_url: String,
    auth_provider: SharedAuthProvider,
    http: RouteAwareClientPool,
    connect_timeout: Duration,
    telemetry: ExecServerTelemetry,
}

impl std::fmt::Debug for EnvironmentRegistryClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnvironmentRegistryClient")
            .field("base_url", &self.base_url)
            .field("auth_provider", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl EnvironmentRegistryClient {

    fn new_with_telemetry(
        base_url: String,
        auth_provider: SharedAuthProvider,
        telemetry: ExecServerTelemetry,
        http_client_factory: HttpClientFactory,
    ) -> Result<Self, ExecServerError> {
        let base_url = normalize_base_url(base_url)?;
        Ok(Self {
            base_url,
            auth_provider,
            http: RouteAwareClientPool::new_without_redirects(http_client_factory, ClientRouteClass::Api),
            connect_timeout: DEFAULT_REMOTE_EXEC_SERVER_CONNECT_TIMEOUT,
            telemetry,
        })
    }

    /// Register the executor public key and obtain the rendezvous allocation.
    /// The returned registration ID is included in each stream's Noise prologue.
    #[tracing::instrument(
        name = "codex.exec_server.remote.register",
        skip_all,
        fields(
            otel.kind = "client",
            otel.name = "codex.exec_server.remote.register",
            result = tracing::field::Empty,
        )
    )]
    async fn register_environment(
        &self,
        environment_id: &str,
        executor_public_key: &NoiseChannelPublicKey,
    ) -> Result<EnvironmentRegistryRegistrationResponse, ExecServerError> {
        let started_at = Instant::now();
        let response = self
            .register_environment_inner(environment_id, executor_public_key)
            .await;
        let result = if response.is_ok() { "success" } else { "error" };
        tracing::Span::current().record("result", result);
        self.telemetry
            .remote_registration_completed(result, started_at.elapsed());
        response
    }

    async fn register_environment_inner(
        &self,
        environment_id: &str,
        executor_public_key: &NoiseChannelPublicKey,
    ) -> Result<EnvironmentRegistryRegistrationResponse, ExecServerError> {
        let url = endpoint_url(&self.base_url, environment_id, "register")?;
        let client = self.http.client_for_url(&url).await
            .map_err(|error| ExecServerError::EnvironmentRegistryConfig(error.to_string()))?;
        let response = client
            .post(url)
            .timeout(self.connect_timeout)
            .headers(self.auth_provider.to_auth_headers())
            .headers(current_trace_context_headers())
            .json(&EnvironmentRegistryRegistrationRequest {
                security_profile: NOISE_RELAY_SECURITY_PROFILE.to_string(),
                executor_public_key: executor_public_key.clone(),
            })
            .send()
            .await?;
        let response: EnvironmentRegistryRegistrationResponse =
            self.parse_json_response(response).await?;
        if response.executor_registration_id.trim().is_empty() {
            return Err(ExecServerError::Protocol(
                "environment registry returned an empty executor registration id".to_string(),
            ));
        }
        validate_rendezvous_url(&response.url)?;
        if response.environment_id != environment_id {
            return Err(ExecServerError::Protocol(
                "environment registry returned a different environment id".to_string(),
            ));
        }
        if response.security_profile != NOISE_RELAY_SECURITY_PROFILE {
            return Err(ExecServerError::Protocol(format!(
                "environment registry returned unsupported security profile `{}`",
                response.security_profile
            )));
        }
        info!(
            noise_event = "registration",
            noise_outcome = "ok",
            security_profile = NOISE_RELAY_SECURITY_PROFILE,
            "Noise executor registration completed"
        );
        debug!(
            environment_id = response.environment_id,
            executor_registration_id = response.executor_registration_id,
            "Noise executor registration details"
        );
        Ok(response)
    }

    /// Authorize one Noise harness key and obtain the full rendezvous bundle.
    async fn connect_environment(
        &self,
        environment_id: &str,
        harness_public_key: NoiseChannelPublicKey,
    ) -> Result<NoiseRendezvousConnectBundle, ExecServerError> {
        let url = endpoint_url(&self.base_url, environment_id, "connect")?;
        let client = self.http.client_for_url(&url).await
            .map_err(|error| ExecServerError::EnvironmentRegistryConfig(error.to_string()))?;
        let response = client
            .post(url)
            .headers(self.auth_provider.to_auth_headers())
            .json(&EnvironmentRegistryConnectRequest { harness_public_key })
            .timeout(self.connect_timeout)
            .send()
            .await?;
        let response: EnvironmentRegistryConnectResponse =
            self.parse_json_response(response).await?;
        if response.environment_id != environment_id {
            return Err(ExecServerError::Protocol(
                "environment registry returned a different environment id".to_string(),
            ));
        }
        if response.security_profile != NOISE_RELAY_SECURITY_PROFILE {
            return Err(ExecServerError::Protocol(format!(
                "environment registry returned unsupported security profile `{}`",
                response.security_profile
            )));
        }
        if response.url.trim().is_empty()
            || response.executor_registration_id.trim().is_empty()
            || response.harness_key_authorization.trim().is_empty()
        {
            return Err(ExecServerError::Protocol(
                "environment registry returned incomplete Noise connection data".to_string(),
            ));
        }
        validate_rendezvous_url(&response.url)?;
        Ok(NoiseRendezvousConnectBundle {
            websocket_url: response.url,
            environment_id: response.environment_id,
            executor_registration_id: response.executor_registration_id,
            executor_public_key: response.executor_public_key,
            harness_key_authorization: response.harness_key_authorization,
        })
    }

    async fn parse_json_response<R>(&self, mut response: HttpResponse) -> Result<R, ExecServerError>
    where
        R: for<'de> Deserialize<'de>,
    {
        if response.status().is_success() {
            return decode_registry_json(response).await;
        }

        let status = response.status();
        let retry_after = registry_retry_after(response.headers(), SystemTime::now());
        let mut body = Vec::new();
        let body_complete = loop {
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break true,
                Err(_) => break false,
            };
            let remaining = (ERROR_BODY_PREVIEW_BYTES + 1).saturating_sub(body.len());
            body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
            if body.len() > ERROR_BODY_PREVIEW_BYTES {
                break false;
            }
        };
        let body = String::from_utf8_lossy(&body);
        // Partial bodies are suitable only for display, not retry classification.
        let error = if body_complete {
            serde_json::from_str::<RegistryErrorBody>(&body)
                .ok()
                .and_then(|body| body.error)
        } else {
            None
        };
        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            return Err(environment_registry_auth_error(status, &body, error));
        }

        Err(environment_registry_http_error(status, &body, error, retry_after))
    }
}

async fn decode_registry_json<R: serde::de::DeserializeOwned>(
    mut response: HttpResponse,
) -> Result<R, ExecServerError> {
    let oversized = || {
        ExecServerError::Protocol(format!(
            "environment registry response exceeds {MAX_REGISTRY_RESPONSE_BYTES} decoded bytes"
        ))
    };
    if response
        .content_length()
        .is_some_and(|length| length > MAX_REGISTRY_RESPONSE_BYTES as u64)
    {
        return Err(oversized());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > MAX_REGISTRY_RESPONSE_BYTES - body.len() {
            return Err(oversized());
        }
        body.extend_from_slice(&chunk);
    }
    // Do not attach body content or deserializer text to an error: the body
    // can include the harness authorization or signed WebSocket URL.
    serde_json::from_slice(&body).map_err(|_| {
        ExecServerError::Protocol("environment registry returned invalid JSON".to_string())
    })
}

#[derive(Clone)]
struct RegistryHarnessKeyValidator {
    client: EnvironmentRegistryClient,
    environment_id: String,
    executor_registration_id: String,
}

impl HarnessKeyValidator for RegistryHarnessKeyValidator {
    /// Authorize the harness key recovered from the first IK message.
    /// Noise proves key possession; the registry decides whether that key may use
    /// this executor. The authorization token and public key are checked together.
    async fn validate_harness_key(
        &self,
        harness_public_key: &NoiseChannelPublicKey,
        authorization: &str,
    ) -> Result<(), ExecServerError> {
        let environment_id = &self.environment_id;
        let url = endpoint_url(
                &self.client.base_url,
                environment_id,
                "validate",
            )?;
        let client = self.client.http.client_for_url(&url).await
            .map_err(|error| ExecServerError::EnvironmentRegistryConfig(error.to_string()))?;
        let response = client
            .post(url)
            .headers(self.client.auth_provider.to_auth_headers())
            .json(&EnvironmentRegistryHarnessKeyValidationRequest {
                executor_registration_id: self.executor_registration_id.clone(),
                harness_public_key: harness_public_key.clone(),
                harness_key_authorization: authorization.to_string(),
            })
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            // The request contains the short-lived authorization. Do not include
            // a response body that might echo it in logs or error chains.
            if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                return Err(ExecServerError::EnvironmentRegistryAuth(format!(
                    "environment registry harness key validation authentication failed ({status})"
                )));
            }
            return Err(ExecServerError::EnvironmentRegistryHttp {
                status,
                code: None,
                message: "environment registry harness key validation failed".to_string(),
                retry_after: None,
            });
        }
        let response: EnvironmentRegistryHarnessKeyValidationResponse =
            decode_registry_json(response).await?;
        if !response.valid {
            return Err(ExecServerError::Protocol(
                "environment registry rejected Noise relay harness key".to_string(),
            ));
        }
        Ok(())
    }
}

/// Noise connection configuration for a Codex harness.
///
/// The provider holds the authenticated registry client so every reconnect
/// receives fresh URL and harness-key authorization material.
#[derive(Clone)]
pub(crate) struct NoiseRendezvousEnvironmentConfig {
    provider: Arc<dyn NoiseRendezvousConnectProvider>,
}

impl std::fmt::Debug for NoiseRendezvousEnvironmentConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NoiseRendezvousEnvironmentConfig")
            .field("provider", &"<redacted>")
            .finish()
    }
}

impl NoiseRendezvousEnvironmentConfig {
    pub(crate) fn new(
        base_url: String,
        environment_id: String,
        bearer_token: String,
        chatgpt_account_id: Option<String>,
        http_client_factory: HttpClientFactory,
    ) -> Result<Self, ExecServerError> {
        let environment_id = normalize_environment_id(environment_id)?;
        let auth_provider = static_bearer_auth_provider(bearer_token, chatgpt_account_id)?;
        let client = EnvironmentRegistryClient::new_with_telemetry(
            base_url,
            auth_provider,
            ExecServerTelemetry::default(),
            http_client_factory,
        )?;
        Ok(Self {
            provider: Arc::new(EnvironmentRegistryNoiseConnectProvider {
                client,
                environment_id,
            }),
        })
    }

    pub(crate) fn connect_provider(&self) -> Arc<dyn NoiseRendezvousConnectProvider> {
        Arc::clone(&self.provider)
    }
}

#[derive(Clone, Debug)]
struct EnvironmentRegistryNoiseConnectProvider {
    client: EnvironmentRegistryClient,
    environment_id: String,
}

impl NoiseRendezvousConnectProvider for EnvironmentRegistryNoiseConnectProvider {
    fn connect_bundle(
        &self,
        harness_public_key: NoiseChannelPublicKey,
    ) -> futures::future::BoxFuture<'_, Result<NoiseRendezvousConnectBundle, ExecServerError>> {
        async move {
            self.client
                .connect_environment(&self.environment_id, harness_public_key)
                .await
        }
        .boxed()
    }
}

#[derive(Clone)]
struct StaticBearerAuthProvider {
    authorization: HeaderValue,
    chatgpt_account_id: Option<HeaderValue>,
}

impl std::fmt::Debug for StaticBearerAuthProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticBearerAuthProvider")
            .field("authorization", &"<redacted>")
            .field(
                "chatgpt_account_id",
                &self.chatgpt_account_id.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl AuthProvider for StaticBearerAuthProvider {
    fn add_auth_headers(&self, headers: &mut HeaderMap) {
        headers.insert(http::header::AUTHORIZATION, self.authorization.clone());
        if let Some(chatgpt_account_id) = &self.chatgpt_account_id {
            headers.insert(
                HeaderName::from_static("chatgpt-account-id"),
                chatgpt_account_id.clone(),
            );
        }
    }
}

fn static_bearer_auth_provider(
    bearer_token: String,
    chatgpt_account_id: Option<String>,
) -> Result<SharedAuthProvider, ExecServerError> {
    let bearer_token = bearer_token.trim();
    if bearer_token.is_empty() {
        return Err(ExecServerError::EnvironmentRegistryConfig(
            "environment registry bearer token is required".to_string(),
        ));
    }
    let authorization =
        HeaderValue::try_from(format!("Bearer {bearer_token}")).map_err(|error| {
            ExecServerError::EnvironmentRegistryConfig(format!(
                "environment registry bearer token is not a valid HTTP header: {error}"
            ))
        })?;
    let chatgpt_account_id = chatgpt_account_id
        .as_deref()
        .map(str::trim)
        .filter(|account_id| !account_id.is_empty())
        .map(|account_id| {
            HeaderValue::try_from(account_id).map_err(|error| {
                ExecServerError::EnvironmentRegistryConfig(format!(
                    "ChatGPT account id is not a valid HTTP header: {error}"
                ))
            })
        })
        .transpose()?;
    Ok(Arc::new(StaticBearerAuthProvider {
        authorization,
        chatgpt_account_id,
    }))
}

/// Configuration for registering an exec-server for remote use.
#[derive(Clone)]
pub struct RemoteEnvironmentConfig {
    pub base_url: String,
    pub environment_id: String,
    pub name: String,
    auth_provider: SharedAuthProvider,
    telemetry: ExecServerTelemetry,
    http_client_factory: HttpClientFactory,
}

impl std::fmt::Debug for RemoteEnvironmentConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteEnvironmentConfig")
            .field("base_url", &self.base_url)
            .field("environment_id", &self.environment_id)
            .field("name", &self.name)
            .field("auth_provider", &"<redacted>")
            .finish()
    }
}

impl RemoteEnvironmentConfig {
    pub fn new(
        base_url: String,
        environment_id: String,
        auth_provider: SharedAuthProvider,
    ) -> Result<Self, ExecServerError> {
        let environment_id = normalize_environment_id(environment_id)?;
        Ok(Self {
            base_url,
            environment_id,
            name: "codex-exec-server".to_string(),
            auth_provider,
            telemetry: ExecServerTelemetry::default(),
            http_client_factory: HttpClientFactory::new(codex_http_client::OutboundProxyPolicy::ReqwestDefault),
        })
    }

    pub fn with_telemetry(mut self, telemetry: ExecServerTelemetry) -> Self {
        self.telemetry = telemetry;
        self
    }

    pub fn with_http_client_factory(mut self, factory: HttpClientFactory) -> Self {
        self.http_client_factory = factory;
        self
    }
}

/// Register an exec-server for remote use and serve requests over Noise.
///
/// The executor identity is generated once per process and reused across
/// reconnects. The registration and rendezvous URL are also reused until
/// rendezvous rejects the URL, at which point the next attempt registers again.
/// The websocket carries cleartext routing metadata and encrypted payloads.
pub async fn run_remote_environment(
    config: RemoteEnvironmentConfig,
    runtime_paths: ExecServerRuntimePaths,
) -> Result<(), ExecServerError> {
    run_remote_environment_with_shutdown(config, runtime_paths, crate::ExecServerShutdown::new())
        .await
}

pub async fn run_remote_environment_with_shutdown(
    config: RemoteEnvironmentConfig,
    runtime_paths: ExecServerRuntimePaths,
    shutdown: crate::ExecServerShutdown,
) -> Result<(), ExecServerError> {
    ensure_rustls_crypto_provider();
    let client = EnvironmentRegistryClient::new_with_telemetry(
        config.base_url.clone(),
        config.auth_provider.clone(),
        config.telemetry.clone(),
        config.http_client_factory.clone(),
    )?;
    let processor =
        ConnectionProcessor::new_with_telemetry(runtime_paths, config.telemetry.clone())
            .with_shutdown(shutdown.clone());
    let result = async {
        let identity = NoiseChannelIdentity::generate().map_err(|error| {
            ExecServerError::Protocol(format!("failed to generate Noise relay identity: {error}"))
        })?;
        let mut backoff = Duration::from_secs(1);
        let public_key = identity.public_key();
        let registration =
            register_with_retry(&client, &config.environment_id, &public_key, &mut backoff);
        let mut response = tokio::select! {
            _ = shutdown.cancelled() => return Ok(()),
            response = registration => response?,
        };

        loop {
            let connection = tokio::select! {
                _ = shutdown.cancelled() => return Ok(()),
                connection = connect_rendezvous(&response.url, &config.telemetry, &config.http_client_factory) => connection,
            };
            match connection {
                Ok(websocket) => {
                    let connected_at = Instant::now();
                    let executor_registration_id = response.executor_registration_id.clone();
                    info!(
                        noise_event = "rendezvous_connection",
                        noise_outcome = "ok",
                        "Noise executor connected to rendezvous"
                    );
                    let disconnect_reason = run_multiplexed_environment(
                        websocket,
                        processor.clone(),
                        response.environment_id.clone(),
                        executor_registration_id.clone(),
                        identity.clone(),
                        RegistryHarnessKeyValidator {
                            client: client.clone(),
                            environment_id: config.environment_id.clone(),
                            executor_registration_id,
                        },
                    )
                    .await;
                    if connected_at.elapsed() >= STABLE_RENDEZVOUS_SESSION {
                        backoff = Duration::from_secs(1);
                    }
                    info!(
                        noise_event = "rendezvous_connection",
                        noise_outcome = "disconnected",
                        noise_reason = disconnect_reason.as_str(),
                        "Noise executor disconnected from rendezvous"
                    );
                    if disconnect_reason == RendezvousDisconnectReason::LocalShutdown {
                        return Ok(());
                    }
                    config.telemetry.remote_reconnect(disconnect_reason.as_str());
                }
                Err(error) => {
                    let registration_rejected = matches!(
                        &error,
                        tokio_tungstenite::tungstenite::Error::Http(response)
                            if matches!(response.status().as_u16(), 401 | 403 | 404 | 410)
                    );
                    warn!(
                        noise_event = "rendezvous_connection",
                        noise_outcome = "error",
                        noise_reason = "websocket_error",
                        "Noise executor failed to connect to rendezvous"
                    );
                    debug!(error = %error, "Noise executor rendezvous connection error");
                    if registration_rejected {
                        config.telemetry.remote_reconnect("registration_rejected");
                        response = tokio::select! {
                            _ = shutdown.cancelled() => return Ok(()),
                            response = register_with_retry(
                            &client,
                            &config.environment_id,
                            &public_key,
                            &mut backoff,
                            ) => response?,
                        };
                    } else {
                        config.telemetry.remote_reconnect("connect_failed");
                    }
                }
            }

            tokio::select! {
                _ = shutdown.cancelled() => return Ok(()),
                _ = wait_before_retry(backoff, None) => {}
            }
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    }
    .await;
    processor.shutdown().await;
    result
}

fn registry_retry_after(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let value = headers.get(http::header::RETRY_AFTER)?.to_str().ok()?.trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        // Honor even an impractically long delay by waiting until shutdown.
        return Some(Duration::from_secs(value.parse().unwrap_or(u64::MAX)));
    }
    let date = httpdate::parse_http_date(value).ok()?;
    date.duration_since(now).ok()
}

async fn wait_before_retry(backoff: Duration, retry_after: Option<Duration>) {
    let sample = u64::from(uuid::Uuid::new_v4().as_fields().0);
    let width_ms = (backoff / 4).as_millis() as u64;
    let jitter = Duration::from_millis(sample % (width_ms + 1));
    let local = backoff - backoff / 4 + jitter;
    let delay = match retry_after {
        Some(floor) => local.max(floor.saturating_add(jitter.min(Duration::from_secs(1)))),
        None => local,
    };
    if let Some(deadline) = tokio::time::Instant::now().checked_add(delay) {
        tokio::time::sleep_until(deadline).await;
    } else {
        std::future::pending::<()>().await;
    }
}

async fn register_with_retry(
    client: &EnvironmentRegistryClient,
    environment_id: &str,
    public_key: &NoiseChannelPublicKey,
    backoff: &mut Duration,
) -> Result<EnvironmentRegistryRegistrationResponse, ExecServerError> {
    loop {
        match client
            .register_environment(environment_id, public_key)
            .await
        {
            Ok(response) => return Ok(response),
            Err(error)
                if matches!(&error,
                    ExecServerError::EnvironmentRegistryRequest(error)
                        if error.is_connect() || error.is_timeout() || error.is_body()
                ) || matches!(&error,
                    ExecServerError::EnvironmentRegistryHttp { status, .. }
                        if status.is_server_error() || matches!(status.as_u16(), 408 | 429)
                ) =>
            {
                warn!("transient environment registration failure; retrying after backoff");
                let retry_after = match error {
                    ExecServerError::EnvironmentRegistryHttp { retry_after, .. } => retry_after,
                    _ => None,
                };
                wait_before_retry(*backoff, retry_after).await;
                *backoff = (*backoff * 2).min(Duration::from_secs(30));
            }
            Err(error) => return Err(error),
        }
    }
}

#[tracing::instrument(
    name = "codex.exec_server.remote.rendezvous.connect",
    skip_all,
    fields(
        otel.kind = "client",
        otel.name = "codex.exec_server.remote.rendezvous.connect",
        result = tracing::field::Empty,
    )
)]
async fn connect_rendezvous(
    url: &str,
    telemetry: &ExecServerTelemetry,
    http_client_factory: &HttpClientFactory,
) -> Result<
    WebSocketConnection,
    tokio_tungstenite::tungstenite::Error,
> {
    let started_at = Instant::now();
    let deadline = tokio::time::Instant::now() + DEFAULT_REMOTE_EXEC_SERVER_CONNECT_TIMEOUT;
    let result = tokio::time::timeout_at(deadline, async {
        let connector = routed_websocket_connector(http_client_factory.clone()).await?;
        let mut request = url.into_client_request()?;
        request
            .headers_mut()
            .extend(current_trace_context_headers());
        connector
            .with_tcp_nodelay()
            .connect_with_deadline(request, noise_relay_websocket_config(), deadline)
            .await
            .map(|(websocket, _)| websocket)
    })
    .await;
    let timeout_error = || tokio_tungstenite::tungstenite::Error::Io(
        std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out connecting to rendezvous"),
    );
    let result = match result {
        Err(_) => Err(timeout_error()),
        Ok(Err(tokio_tungstenite::tungstenite::Error::Io(error)))
            if error.kind() == std::io::ErrorKind::TimedOut => Err(timeout_error()),
        Ok(result) => result,
    };
    let result_name = if result.is_ok() { "success" } else { "error" };
    tracing::Span::current().record("result", result_name);
    telemetry.remote_rendezvous_completed(result_name, started_at.elapsed());
    result
}

fn validate_rendezvous_url(value: &str) -> Result<(), ExecServerError> {
    let url = url::Url::parse(value).map_err(|_| {
        ExecServerError::Protocol(
            "environment registry returned an invalid rendezvous URL".to_string(),
        )
    })?;
    if !matches!(url.scheme(), "ws" | "wss") || url.host_str().is_none() {
        return Err(ExecServerError::Protocol(
            "environment registry returned an invalid rendezvous URL".to_string(),
        ));
    }
    value.into_client_request().map_err(|_| {
        ExecServerError::Protocol(
            "environment registry returned an invalid rendezvous URL".to_string(),
        )
    })?;
    Ok(())
}

fn normalize_environment_id(environment_id: String) -> Result<String, ExecServerError> {
    let environment_id = environment_id.trim().to_string();
    if environment_id.is_empty() {
        return Err(ExecServerError::EnvironmentRegistryConfig(
            "environment id is required for remote exec-server registration".to_string(),
        ));
    }
    Ok(environment_id)
}

#[derive(Deserialize)]
struct RegistryErrorBody {
    error: Option<RegistryError>,
}

#[derive(Deserialize)]
struct RegistryError {
    code: Option<String>,
    message: Option<String>,
}

fn normalize_base_url(base_url: String) -> Result<String, ExecServerError> {
    let trimmed = base_url.trim().trim_end_matches('/').to_string();
    if trimmed.is_empty() {
        return Err(ExecServerError::EnvironmentRegistryConfig(
            "environment registry base URL is required".to_string(),
        ));
    }
    Ok(trimmed)
}

fn endpoint_url(
    base_url: &str,
    environment_id: &str,
    operation: &str,
) -> Result<String, ExecServerError> {
    // URL path builders normalize dot segments; they cannot identify an environment.
    if matches!(environment_id, "." | "..") {
        return Err(ExecServerError::EnvironmentRegistryConfig(
            "environment id must not be a URL dot segment".to_string(),
        ));
    }
    let mut url = url::Url::parse(base_url)
        .map_err(|error| ExecServerError::EnvironmentRegistryConfig(error.to_string()))?;
    url.path_segments_mut()
        .map_err(|()| {
            ExecServerError::EnvironmentRegistryConfig(
                "environment registry URL must support path segments".to_string(),
            )
        })?
        .pop_if_empty()
        .extend(["cloud", "environment", environment_id, operation]);
    Ok(url.into())
}

fn environment_registry_auth_error(
    status: StatusCode,
    body: &str,
    error: Option<RegistryError>,
) -> ExecServerError {
    let message = error
        .and_then(|error| error.message)
        .and_then(|message| preview_error_body(&message))
        .or_else(|| preview_error_body(body))
        .unwrap_or_else(|| "empty error body".to_string());
    ExecServerError::EnvironmentRegistryAuth(format!(
        "environment registry authentication failed ({status}): {message}"
    ))
}

fn environment_registry_http_error(
    status: StatusCode,
    body: &str,
    error: Option<RegistryError>,
    retry_after: Option<Duration>,
) -> ExecServerError {
    let (code, message) = error
        .map(|error| {
            (
                error.code.and_then(|code| preview_error_body(&code)),
                error
                    .message
                    .and_then(|message| preview_error_body(&message))
                    .unwrap_or_else(|| {
                        preview_error_body(body).unwrap_or_else(|| "empty error body".to_string())
                    }),
            )
        })
        .unwrap_or_else(|| {
            (
                None,
                preview_error_body(body)
                    .unwrap_or_else(|| "empty or malformed error body".to_string()),
            )
        });
    ExecServerError::EnvironmentRegistryHttp {
        status,
        code,
        message,
        retry_after,
    }
}

fn preview_error_body(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() <= ERROR_BODY_PREVIEW_BYTES {
        return Some(trimmed.to_string());
    }
    const SUFFIX: &str = " [truncated]";
    let mut end = ERROR_BODY_PREVIEW_BYTES - SUFFIX.len();
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    Some(format!("{}{SUFFIX}", &trimmed[..end]))
}


