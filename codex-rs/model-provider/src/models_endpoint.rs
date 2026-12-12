use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use codex_api::ModelsClient;
use codex_api::ModelsListResult;
use codex_api::RequestTelemetry;
use codex_api::ReqwestTransport;
use codex_api::TransportError;
use codex_api::auth_header_telemetry;
use codex_api::map_api_error;
use codex_feedback::FeedbackRequestTags;
use codex_feedback::emit_feedback_request_tags_with_auth_env;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientFactory;
use codex_http_client::RouteAwareClientPool;
use codex_login::AuthEnvTelemetry;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_login::collect_auth_env_telemetry;
use codex_login::default_client::create_client_pool_with_headers;
use codex_login::default_client::default_headers;
use codex_models_manager::manager::ModelsEndpointClient;
use codex_models_manager::manager::ModelsEndpointFuture;
use codex_models_manager::manager::ModelsFetchResult;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CoreResult;
use codex_response_debug_context::extract_response_debug_context;
use codex_response_debug_context::telemetry_transport_error_message;
use http::HeaderMap;
use http::header::IF_NONE_MATCH;
use tokio::time::Instant;
use tokio::time::timeout_at;

use crate::auth::resolve_unscoped_provider_auth;

const MODELS_NETWORK_TIMEOUT: Duration = Duration::from_secs(5);
const MODELS_ENDPOINT: &str = "/models";

/// Base of the service whose catalog and requests this account authority uses.
/// Catalog snapshots are scoped to it, so a loopback catalog never serves ChatGPT.
pub(crate) fn service_base_url(auth_manager: Option<&AuthManager>) -> &str {
    auth_manager
        .and_then(AuthManager::openai_base_url)
        .unwrap_or(codex_model_provider_info::CHATGPT_CODEX_BASE_URL)
}

/// ChatGPT Codex catalog endpoint.
#[derive(Debug)]
pub(crate) struct OpenAiModelsEndpoint {
    auth_manager: Option<Arc<AuthManager>>,
    transport_builder: RouteAwareModelsTransportBuilder,
}

impl OpenAiModelsEndpoint {
    pub(crate) fn new(auth_manager: Option<Arc<AuthManager>>) -> Self {
        Self {
            auth_manager,
            transport_builder: RouteAwareModelsTransportBuilder::default(),
        }
    }

    pub(crate) fn current_cache_identity(&self) -> String {
        Self::cache_identity_for_auth_identity(
            service_base_url(self.auth_manager.as_deref()),
            crate::auth::provider_cache_auth_identity(self.auth_manager.as_deref()),
        )
    }

    pub(crate) fn cache_identity_for_auth_identity(
        service_base_url: &str,
        auth_identity: crate::auth::ProviderCacheAuthIdentity,
    ) -> String {
        use sha2::Digest;
        let mut hash = sha2::Sha256::new();
        // Do not confer Lite capability on snapshots cached before discovery verified it.
        hash.update(b"CODEX_MODELS_CACHE_CHATGPT_RESPONSES_LITE_V3\0");
        hash.update(service_base_url.as_bytes());
        hash.update([0]);
        hash.update(auth_identity.account_scope_digest.as_bytes());
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let digest = hash.finalize();
        let mut identity = String::with_capacity(digest.len() * 2);
        for byte in digest {
            identity.push(char::from(HEX[usize::from(byte >> 4)]));
            identity.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        identity
    }

    async fn list_models_for_identity(
        &self,
        client_version: &str,
        http_client_factory: HttpClientFactory,
        etag: Option<&str>,
        expected_identity: &str,
    ) -> CoreResult<ModelsFetchResult> {
        let _timer =
            codex_otel::start_global_timer("codex.remote_models.fetch_update.duration_ms", &[]);
        let mut headers = HeaderMap::new();
        if let Some(etag) = etag {
            headers.insert(
                IF_NONE_MATCH,
                etag.parse().map_err(|err| {
                    CodexErr::InvalidRequest(format!("invalid models ETag validator: {err}"))
                })?,
            );
        }
        let (auth, api_auth) = resolve_unscoped_provider_auth(self.auth_manager.as_ref()).await?;
        let request_identity = Self::cache_identity_for_auth_identity(
            service_base_url(self.auth_manager.as_deref()),
            crate::auth::provider_cache_auth_identity_for_auth(
                auth.as_ref(),
                self.auth_manager.as_deref(),
            ),
        );
        if expected_identity != request_identity {
            return Err(CodexErr::InvalidRequest(
                "model catalog authentication changed before dispatch".into(),
            ));
        }
        let auth_mode = auth.as_ref().map(CodexAuth::auth_mode);
        let api_provider = crate::provider::request_api_provider(self.auth_manager.as_deref())?;
        let request_url =
            ModelsClient::<ReqwestTransport>::request_url(&api_provider, client_version);
        let auth_telemetry = auth_header_telemetry(api_auth.as_ref());

        let request_telemetry: Arc<dyn RequestTelemetry> = Arc::new(ModelsRequestTelemetry {
            auth_mode: auth_mode.map(|_| "Chatgpt".to_string()),
            auth_header_attached: auth_telemetry.attached,
            auth_header_name: auth_telemetry.name,
            auth_env: self.auth_env(),
        });
        let deadline = Instant::now() + MODELS_NETWORK_TIMEOUT;
        timeout_at(deadline, async {
            let transport = self
                .transport_for(http_client_factory);
            let client = ModelsClient::new(transport, api_provider, api_auth)
                .with_telemetry(Some(request_telemetry));
            client
                .list_models_conditional_until(request_url, headers, Some(deadline))
                .await
                .map_err(map_api_error)
                .and_then(|result| match result {
                    ModelsListResult::Modified { models, etag } => {
                        Ok(ModelsFetchResult::Modified { models, etag })
                    }
                    ModelsListResult::NotModified if etag.is_some() => {
                        Ok(ModelsFetchResult::NotModified)
                    }
                    ModelsListResult::NotModified => Err(CodexErr::InvalidRequest(
                        "models endpoint returned 304 without an ETag validator".to_string(),
                    )),
                })
        })
        .await
        .map_err(|_| CodexErr::Timeout)?
    }

    fn transport_for(&self, http_client_factory: HttpClientFactory) -> ReqwestTransport {
        ReqwestTransport::from_client_pool(self.transport_builder.pool_for(http_client_factory))
    }

    fn auth_env(&self) -> AuthEnvTelemetry {
        collect_auth_env_telemetry()
    }
}

impl ModelsEndpointClient for OpenAiModelsEndpoint {
    fn prepare_auth(&self) -> ModelsEndpointFuture<'_, CoreResult<()>> {
        Box::pin(async move {
            if self.auth_manager.as_ref().is_none_or(|manager| !manager.has_auth()) {
                resolve_unscoped_provider_auth(self.auth_manager.as_ref()).await?;
            }
            Ok(())
        })
    }

    fn list_models_for_identity<'a>(
        &'a self,
        client_version: &'a str,
        http_client_factory: HttpClientFactory,
        etag: Option<&'a str>,
        expected_identity: &'a str,
    ) -> ModelsEndpointFuture<'a, CoreResult<ModelsFetchResult>> {
        Box::pin(OpenAiModelsEndpoint::list_models_for_identity(
            self,
            client_version,
            http_client_factory,
            etag,
            expected_identity,
        ))
    }
}

#[derive(Debug, Default)]
struct RouteAwareModelsTransportBuilder {
    pool: Mutex<Option<(HttpClientFactory, HeaderMap, RouteAwareClientPool)>>,
}

impl RouteAwareModelsTransportBuilder {
    fn pool_for(&self, factory: HttpClientFactory) -> RouteAwareClientPool {
        self.pool_for_defaults(
            factory,
            default_headers(),
        )
    }

    fn pool_for_defaults(
        &self,
        factory: HttpClientFactory,
        headers: HeaderMap,
    ) -> RouteAwareClientPool {
        let mut cached = self
            .pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((previous, previous_headers, pool)) = cached.as_ref()
            && previous == &factory
            && previous_headers == &headers
        {
            return pool.clone();
        }
        let pool = create_client_pool_with_headers(
            factory.clone(),
            ClientRouteClass::Api,
            headers.clone(),
        );
        *cached = Some((factory, headers, pool.clone()));
        pool
    }
}

#[derive(Clone)]
struct ModelsRequestTelemetry {
    auth_mode: Option<String>,
    auth_header_attached: bool,
    auth_header_name: Option<&'static str>,
    auth_env: AuthEnvTelemetry,
}

impl RequestTelemetry for ModelsRequestTelemetry {
    fn on_request(
        &self,
        attempt: u64,
        status: Option<http::StatusCode>,
        error: Option<&TransportError>,
        duration: Duration,
    ) {
        self.observe_request(attempt, status, error, duration, false);
    }

    fn on_request_cancelled(&self, attempt: u64, duration: Duration) {
        self.observe_request(attempt, None, None, duration, true);
    }
}

impl ModelsRequestTelemetry {
    fn observe_request(
        &self,
        attempt: u64,
        status: Option<http::StatusCode>,
        error: Option<&TransportError>,
        duration: Duration,
        cancelled: bool,
    ) {
        let success = status
            .is_some_and(|code| code.is_success() || code == http::StatusCode::NOT_MODIFIED)
            && error.is_none() && !cancelled;
        let error_message = if cancelled {
            Some("request cancelled".into())
        } else {
            error.map(telemetry_transport_error_message)
        };
        let response_debug = error
            .map(extract_response_debug_context)
            .unwrap_or_default();
        let status = status.map(|status| status.as_u16());
        tracing::event!(
            target: "codex_otel.log_only",
            tracing::Level::INFO,
            event.name = "codex.api_request",
            duration_ms = %duration.as_millis(),
            http.response.status_code = status,
            success = success,
            cancelled,
            error.message = error_message.as_deref(),
            attempt = attempt,
            endpoint = MODELS_ENDPOINT,
            auth.header_attached = self.auth_header_attached,
            auth.header_name = self.auth_header_name,
            auth.env_refresh_token_url_override_present = self.auth_env.refresh_token_url_override_present,
            auth.request_id = response_debug.request_id.as_deref(),
            auth.cf_ray = response_debug.cf_ray.as_deref(),
            auth.error = response_debug.auth_error.as_deref(),
            auth.error_code = response_debug.auth_error_code.as_deref(),
            auth.mode = self.auth_mode.as_deref(),
        );
        tracing::event!(
            target: "codex_otel.trace_safe",
            tracing::Level::INFO,
            event.name = "codex.api_request",
            duration_ms = %duration.as_millis(),
            http.response.status_code = status,
            success = success,
            cancelled,
            error.message = error_message.as_deref(),
            attempt = attempt,
            endpoint = MODELS_ENDPOINT,
            auth.header_attached = self.auth_header_attached,
            auth.header_name = self.auth_header_name,
            auth.env_refresh_token_url_override_present = self.auth_env.refresh_token_url_override_present,
            auth.request_id = response_debug.request_id.as_deref(),
            auth.cf_ray = response_debug.cf_ray.as_deref(),
            auth.error = response_debug.auth_error.as_deref(),
            auth.error_code = response_debug.auth_error_code.as_deref(),
            auth.mode = self.auth_mode.as_deref(),
        );
        emit_feedback_request_tags_with_auth_env(
            &FeedbackRequestTags {
                endpoint: MODELS_ENDPOINT,
                auth_header_attached: self.auth_header_attached,
                auth_header_name: self.auth_header_name,
                auth_mode: self.auth_mode.as_deref(),
                auth_retry_after_unauthorized: None,
                auth_recovery_mode: None,
                auth_recovery_phase: None,
                auth_connection_reused: None,
                auth_request_id: response_debug.request_id.as_deref(),
                auth_cf_ray: response_debug.cf_ray.as_deref(),
                auth_error: response_debug.auth_error.as_deref(),
                auth_error_code: response_debug.auth_error_code.as_deref(),
                auth_recovery_followup_success: None,
                auth_recovery_followup_status: None,
            },
            &self.auth_env,
        );
    }
}

