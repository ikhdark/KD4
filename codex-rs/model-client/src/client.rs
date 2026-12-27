//! Session- and turn-scoped helpers for talking to model provider APIs.
//!
//! `ModelClient` is intended to live for the lifetime of a Codex session and holds the stable
//! configuration and state needed to talk to a provider (auth, conversation id,
//! and reusable WebSocket state).
//!
//! Per-turn settings (model selection, reasoning controls, telemetry context, and turn metadata)
//! are passed explicitly to streaming and unary methods so that the turn lifetime is visible at the
//! call site.
//!
//! A [`ModelClientSession`] is created per turn and is used to stream one or more Responses API
//! requests during that turn. It caches a Responses WebSocket connection (opened lazily) and stores
//! per-turn state such as the `x-codex-turn-state` token used for sticky routing.
//!
//! Speculative WebSocket setup is transport-only. The turn may adopt a startup dial,
//! but only an ordinary dispatch sends a request and establishes response ancestry.

mod attempt;
mod auth_recovery;
mod cache_receipts;
mod dispatch;
mod history;
mod logical_context_hash;
mod preconnect;
mod reasoning_effort;
mod request;
mod request_measurements;
mod retained_capture;
mod scripted_model;
mod session;
mod stream;
mod telemetry;
mod transport;

pub use attempt::is_service_tier_label;
pub use cache_receipts::CACHE_COLD_AFTER_SECS;
pub use codex_api::X_CODEX_TURN_STATE_HEADER;
pub use preconnect::WebsocketPreconnectOutcome;
pub use retained_capture::RetainedRequestCapture;
pub use retained_capture::RetainedRequestCaptureCallback;
pub use retained_capture::RetainedRequestEvidence;
pub use retained_capture::RetainedRequestIdentity;
pub use scripted_model::{ScriptedModel, ScriptedReply, ScriptedReplyFuture, ScriptedRequest};
pub(crate) use history::omit_response_item_id_from_wire;
pub(crate) use history::websocket_history_items_match;
pub(crate) use retained_capture::PendingRequestCapture;

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;
use std::time::Instant;

use auth_recovery::AuthRequestTelemetryContext;
use codex_api::Provider as ApiProvider;
use codex_api::ResponsesApiRequest;
use codex_api::ResponsesWebsocketConnection as ApiWebSocketConnection;
use codex_api::SharedAuthProvider;
use codex_http_client::HttpClientFactory;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_model_provider::SharedModelProvider;
use codex_model_provider::create_model_provider;
use codex_models_manager::manager::SharedModelsManager;
use codex_otel::SessionTelemetry;
use codex_protocol::ThreadId;
use codex_protocol::auth::AuthMode;
use codex_protocol::config_types::Verbosity as VerbosityConfig;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::protocol::SessionSource;
use codex_turn_timing::TurnTimingState;
use http::HeaderMap as ApiHeaderMap;
use http::HeaderValue;
use request_measurements::LogicalInputMeasurementCache;
use retained_capture::RetainedRequestCaptureSink;
use tokio::sync::oneshot;
use tracing::warn;
use uuid::Uuid;

use crate::attestation::AttestationProvider;
use crate::client_common::ResponseAttemptIdentity;
use crate::responses_metadata::CodexResponsesMetadata;
use history::{
    PendingWebsocketHistory, WebsocketHistoryBaseline, WebsocketHistorySeed,
    ordered_json_values_match,
};
use request::{RequestSchemaSerializationCache, ResponsesLitePrefixCache};
use session::WebsocketTransportCache;
use telemetry::PreconnectedWebsocketTiming;

pub const OPENAI_BETA_HEADER: &str = "OpenAI-Beta";
pub use codex_api::X_CODEX_INSTALLATION_ID_HEADER;
pub use reasoning_effort::request_effort_for_model;
pub use reasoning_effort::validate_reasoning_effort;
pub use reasoning_effort::validate_request_effort_for_model;
use cache_receipts::CacheComparisonCompletion;
use cache_receipts::CacheForecast;
use cache_receipts::CacheReceipt;
use cache_receipts::PromptContextMeasurementDispatch;
use cache_receipts::PromptContextMeasurements;
pub const X_CODEX_TURN_METADATA_HEADER: &str = "x-codex-turn-metadata";
pub const X_CODEX_PARENT_THREAD_ID_HEADER: &str = "x-codex-parent-thread-id";
pub const X_CODEX_WINDOW_ID_HEADER: &str = "x-codex-window-id";
pub const X_CODEX_ROUTING_HINT_HEADER: &str = "x-codex-routing-hint";
pub const X_OPENAI_SUBAGENT_HEADER: &str = "x-openai-subagent";
pub const X_RESPONSESAPI_INCLUDE_TIMING_METRICS_HEADER: &str =
    "x-responsesapi-include-timing-metrics";
const RESPONSES_ENDPOINT: &str = "/responses";

fn new_sampling_request_id() -> String {
    Uuid::now_v7().to_string()
}

fn new_attempt_id() -> String {
    Uuid::now_v7().to_string()
}

fn new_attempt_identity(sampling_request_id: &str) -> ResponseAttemptIdentity {
    ResponseAttemptIdentity {
        sampling_request_id: sampling_request_id.to_owned(),
        physical_attempt_id: new_attempt_id(),
    }
}

/// Session-scoped state shared by all [`ModelClient`] clones.
///
/// This is intentionally kept minimal so `ModelClient` does not need to hold a full `Config`. Most
/// configuration is per turn and is passed explicitly to streaming/unary methods.
#[derive(Debug)]
struct ModelClientState {
    thread_id: ThreadId,
    provider: SharedModelProvider,
    exec_cache_group: Option<Uuid>,
    session_source: SessionSource,
    originator: String,
    model_verbosity: Option<VerbosityConfig>,
    beta_features_header: Option<String>,
    attestation_provider: Option<Arc<dyn AttestationProvider>>,
    cached_websocket_transport: StdMutex<WebsocketTransportCache>,
    request_schema_cache: StdMutex<RequestSchemaSerializationCache>,
    responses_lite_prefix: StdMutex<ResponsesLitePrefixCache>,
    /// Prompt-context diagnostics ordered by request readiness across all thread sessions.
    ///
    /// Every turn-scoped [`ModelClientSession`] shares this cell, so a turn's first request is
    /// compared with the previous turn's final request instead of reporting no predecessor. The
    /// comparison still withholds reuse eligibility when the cache key, a dispatched setting such
    /// as the model or service tier, an ordered prefix section, or a fixed prefix item changed.
    prompt_context_measurements: Arc<StdMutex<PromptContextMeasurements>>,
    startup_timing: Option<Arc<codex_turn_timing::startup_timing::StartupTimingState>>,
    retained_capture: StdMutex<RetainedRequestCaptureSink>,
    /// Answers this thread's requests in process. No account, catalog service or socket is used.
    scripted_model: Option<Arc<dyn scripted_model::ScriptedModel>>,
}

/// Resolved API client setup for a single request attempt.
///
/// Keeping this as a single bundle ensures prewarm and normal request paths
/// share the same auth/provider setup flow.
struct CurrentClientSetup {
    auth: Option<CodexAuth>,
    api_provider: ApiProvider,
    auth_policy_epoch: Option<u64>,
    api_auth: SharedAuthProvider,
    include_attestation: bool,
}

pub type AttemptPreparedCallback = Arc<
    dyn Fn(
            ResponseAttemptIdentity,
        )
            -> futures::future::BoxFuture<'static, Result<Option<tokio::sync::OwnedMutexGuard<()>>>>
        + Send
        + Sync,
>;

/// A session-scoped client for model-provider API calls.
///
/// This holds configuration and state that should be shared across turns within a Codex session
/// (auth, provider selection, thread id, the reusable WebSocket, and the prompt-context
/// diagnostic baseline that a turn's first request is compared against).
///
/// Turn-scoped settings (model selection, reasoning controls, telemetry context, and turn
/// metadata) are passed explicitly to the relevant methods to keep turn lifetime visible at the
/// call site.
///
#[derive(Debug, Clone)]
pub struct ModelClient {
    state: Arc<ModelClientState>,
    http_client_factory: HttpClientFactory,
    models_manager: Option<SharedModelsManager>,
}

/// A turn-scoped streaming session created from a [`ModelClient`].
///
/// The session establishes a Responses WebSocket connection lazily and reuses it across multiple
/// requests within the turn. It also caches per-turn state:
///
/// - The last full request, so subsequent calls can reuse incremental websocket request payloads
///   only when the current request is an incremental extension of the previous one.
/// - The `x-codex-turn-state` sticky-routing token, which must be replayed for all requests within
///   the same turn.
///
/// Create a fresh `ModelClientSession` for each Codex turn. Reusing it across turns would replay
/// the previous turn's sticky-routing token into the next turn, which violates the client/server
/// contract and can cause routing bugs.
pub struct ModelClientSession {
    client: ModelClient,
    websocket_session: WebsocketSession,
    publish_websocket_transport: bool,
    accepted_websocket_ancestry: bool,
    websocket_ancestry_auth_mode: Option<AuthMode>,
    pending_websocket_preconnect: Option<preconnect::PendingPreconnect>,
    preconnect_failure_setup: Option<Arc<StdMutex<Option<WebsocketSetupFingerprint>>>>,
    failed_websocket_setup: Option<WebsocketSetupFingerprint>,
    dispatched_account: Option<crate::account_identity::AccountChangeIdentity>,
    // This stream-open result only; never search older turn entries for a source.
    stream_retry_source: Option<ResponseAttemptIdentity>,
    preconnect_failure_credit: bool,
    /// A receipt-bearing request invalidated provider inheritance. Subsequent
    /// requests must keep using the unreplaced logical history while those
    /// substitutions remain, though they may inherit a replacement response.
    tool_history_fail_open_pending: bool,
    // Per stream-open call; cancellation is conservative after transport handoff.
    request_entered_transport: bool,
    /// Managed route, seat and credential epoch for the handed-off stream.
    dispatched_cache_scope: Option<[u8; 32]>,
    /// One-shot replacement dial for this turn's interrupted response.
    steer_redial: Option<session::SteerRedial>,
    effective_input: Option<codex_api::ResponsesInput>,
    /// Exact source of the selected full logical input, before lossless request-local
    /// body sharing. Transport suffixes and unselected fallbacks are not consumption.
    effective_consumption_input: Option<Arc<[ResponseItem]>>,
    turn_timing: Option<Arc<TurnTimingState>>,
    startup_timing: Option<Arc<codex_turn_timing::startup_timing::StartupTimingState>>,
    logical_sampling_request_count: u32,
    /// Whether the latest dispatch advanced `logical_sampling_request_count`, so an outer
    /// replay of that same request can reuse its Initial/Continuation kind.
    last_logical_request_counted: bool,
    logical_context_hash: logical_context_hash::LogicalContextHash,
    logical_input_measurements: LogicalInputMeasurementCache,
    /// Baseline publication and pending predecessor ownership are thread-scoped together.
    /// A new turn can follow a completed response whose optional diagnostics are still pending.
    prompt_context_measurements: Arc<StdMutex<PromptContextMeasurements>>,
    /// Turn state for sticky routing.
    ///
    /// A turn-local `OnceLock` retains the server's `x-codex-turn-state` token
    /// from the upgrade or response metadata. Replay it in client metadata and
    /// on reconnect for the same provider setup and model.
    ///
    /// This is a contract between the client and server: we receive it at turn start,
    /// keep sending it unchanged between turn requests (e.g., for retries, incremental
    /// appends, or continuation requests), and must not send it between different turns.
    turn_state: session::TurnRouting,
}

#[derive(Debug, Clone)]
struct LastResponse {
    response_id: String,
    items_added: Arc<[ResponseItem]>,
}

#[derive(Debug, Default)]
struct WebsocketSession {
    connection: Option<ApiWebSocketConnection>,
    /// Local transport lifetime identity, also present without startup capture.
    diagnostic_connection_id: Option<String>,
    preconnected_timing: Option<PreconnectedWebsocketTiming>,
    /// True only for the transport selected by startup-dial adoption, not a
    /// fresh turn preconnect that also reports connection reuse at dispatch.
    adopted_startup_dial: bool,
    startup_observation: Option<codex_turn_timing::startup_timing::StartupConnectionObservation>,
    /// When `connection` was established; drives rotation before the server's age limit.
    connected_at: Option<Instant>,
    /// How long `connection`'s handshake took, whichever owner dialed it.
    dial_duration: Option<Duration>,
    /// Actual handshake hint, independent of the per-response service tier.
    routing_hint: Option<HeaderValue>,
    /// `session-id` sent in this connection's handshake.
    transport_session_id: Option<String>,
    setup_fingerprint: Option<WebsocketSetupFingerprint>,
    last_request: Option<ResponsesApiRequest>,
    /// Set only for ancestry admitted to the shared cache after a completed turn.
    cached_accepted_ancestry: bool,
    last_request_history: Option<WebsocketHistoryBaseline>,
    pending_history: Option<PendingWebsocketHistory>,
    /// Survives a transport reset, where `last_request` and its baseline do not.
    history_seed: Option<WebsocketHistorySeed>,
    next_history_generation: u64,
    last_response_rx: Option<oneshot::Receiver<LastResponse>>,
    last_response: Option<Arc<LastResponse>>,
    connection_reused: StdMutex<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WebsocketSetupFingerprint([u8; 32]);

/// Preserve the original failure and the setup it belongs to through startup handoff.
pub struct StartupWebsocketPreconnectFailure {
    error: CodexErr,
    setup: Option<WebsocketSetupFingerprint>,
}

impl From<CodexErr> for StartupWebsocketPreconnectFailure {
    fn from(error: CodexErr) -> Self {
        Self { error, setup: None }
    }
}

impl WebsocketSession {
    fn into_transport_only(mut self) -> Self {
        self.last_request = None;
        self.cached_accepted_ancestry = false;
        self.last_request_history = None;
        self.pending_history = None;
        self.history_seed = None;
        self.next_history_generation = 0;
        self.last_response_rx = None;
        self.last_response = None;
        self.set_connection_reused(/*connection_reused*/ false);
        self
    }

    fn set_connection_reused(&self, connection_reused: bool) {
        *self
            .connection_reused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = connection_reused;
    }

    fn connection_reused(&self) -> bool {
        *self
            .connection_reused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl ModelClient {
    #[allow(clippy::too_many_arguments)]
    /// Creates a new session-scoped `ModelClient`.
    ///
    /// All arguments are expected to be stable for the lifetime of a Codex session. Per-turn values
    /// are passed to [`ModelClientSession::stream`] (and other turn-scoped methods) explicitly. The
    /// HTTP client factory must come from the effective session configuration so every transport
    /// observes the resolved outbound proxy policy.
    pub fn new(
        auth_manager: Option<Arc<AuthManager>>,
        thread_id: ThreadId,
        session_source: SessionSource,
        originator: String,
        model_verbosity: Option<VerbosityConfig>,
        beta_features_header: Option<String>,
        attestation_provider: Option<Arc<dyn AttestationProvider>>,
        http_client_factory: HttpClientFactory,
    ) -> Self {
        let model_provider = create_model_provider(auth_manager);
        Self {
            state: Arc::new(ModelClientState {
                thread_id,
                provider: model_provider,
                // Snapshot the opt-in once, for root exec jobs only. Keep the raw
                // caller label out of metadata, headers, debug state and requests.
                exec_cache_group: if matches!(session_source, SessionSource::Exec) {
                    std::env::var("CODEX_EXEC_CACHE_GROUP")
                        .ok()
                        .filter(|group| !group.trim().is_empty())
                        .map(|group| Uuid::new_v5(&Uuid::NAMESPACE_OID, group.trim().as_bytes()))
                } else {
                    None
                },
                session_source,
                originator,
                model_verbosity,
                beta_features_header,
                attestation_provider,
                cached_websocket_transport: StdMutex::new(WebsocketTransportCache::default()),
                request_schema_cache: StdMutex::new(RequestSchemaSerializationCache::default()),
                responses_lite_prefix: StdMutex::default(),
                prompt_context_measurements: Arc::default(),
                startup_timing: None,
                retained_capture: StdMutex::default(),
                scripted_model: None,
            }),
            http_client_factory,
            models_manager: None,
        }
    }

    pub fn with_models_manager(mut self, manager: SharedModelsManager) -> Self {
        self.models_manager = Some(manager);
        self
    }

    /// Synchronous scheduling hint; the dial rechecks the resolved auth snapshot.
    pub fn startup_attestation_ready_hint(&self) -> bool {
        self.startup_attestation_ready(self.state.provider.supports_attestation())
    }

    fn startup_attestation_ready(&self, include_attestation: bool) -> bool {
        !include_attestation
            || self.state.attestation_provider.as_ref()
                .is_none_or(|provider| provider.supports_startup_requests())
    }

    /// Returns auth + provider configuration resolved from the current session auth state.
    ///
    /// This centralizes setup used by both prewarm and normal request paths so they stay in
    /// lockstep when auth/provider resolution changes.
    async fn current_client_setup(&self) -> Result<CurrentClientSetup> {
        if self.state.scripted_model.is_some() {
            return Ok(scripted_model::client_setup());
        }
        let setup = self
            .state
            .provider
            .resolve_client_setup()
            .await?;
        let include_attestation = self.state.provider.supports_attestation_for_auth(setup.auth.as_ref());
        Ok(CurrentClientSetup {
            auth: setup.auth,
            include_attestation,
            api_provider: setup.api_provider,
            api_auth: setup.resolved_auth.auth,
            auth_policy_epoch: setup.resolved_auth.policy_epoch,
        })
    }

    pub async fn prewarm_auth(&self) -> Result<()> {
        self.current_client_setup().await.map(|_| ())
    }
}

pub fn add_originator_header(headers: &mut ApiHeaderMap, originator: &str) {
    let default_originator = codex_login::default_client::originator();
    if originator == default_originator.value.as_str() {
        return;
    }

    match HeaderValue::from_str(originator) {
        Ok(header_value) => {
            headers.insert("originator", header_value);
        }
        Err(err) => {
            warn!(target: "codex_core::client", "ignoring invalid thread originator header value: {err}");
        }
    }
}

struct WebsocketConnectParams<'a> {
    model: &'a str,
    session_telemetry: &'a SessionTelemetry,
    api_provider: codex_api::Provider,
    api_auth: SharedAuthProvider,
    include_attestation: bool,
    responses_metadata: &'a CodexResponsesMetadata,
    auth_context: AuthRequestTelemetryContext,
    routing_hint: Option<HeaderValue>,
    /// Only a foreground continuation can inherit the interrupted handshake.
    steer_request: Option<(&'a ModelInfo, &'a ResponsesApiRequest)>,
    transport_session_id: String,
    preconnect: bool,
    /// Longest silence the request about to use this connection may take.
    progress_deadline: Option<Duration>,
}
