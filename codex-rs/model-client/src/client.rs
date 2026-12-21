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
//! WebSocket prewarm is a v2-only `response.create` with `generate=false`; it waits for completion
//! so the next request can reuse the same connection and `previous_response_id`.
//!
//! Turn execution performs prewarm as a best-effort step before the first stream request so the
//! subsequent request can reuse the same connection.
//!
//! ## Retry-Budget Tradeoff
//!
//! WebSocket prewarm is treated as the first websocket connection attempt for a turn. If it
//! fails, the retry owner can reconnect before any generation has been dispatched.

mod attempt;
mod auth_recovery;
mod dispatch;
mod history;
mod logical_context_hash;
mod preconnect;
mod request;
mod request_measurements;
mod retained_capture;
mod session;
mod stream;
mod telemetry;
mod transport;

pub use attempt::is_service_tier_label;
pub use codex_api::X_CODEX_TURN_STATE_HEADER;
pub use retained_capture::RetainedRequestCapture;
pub use retained_capture::RetainedRequestCaptureCallback;
pub use retained_capture::RetainedRequestEvidence;
pub use retained_capture::RetainedRequestIdentity;
pub(crate) use history::omit_response_item_id_from_wire;
pub(crate) use history::websocket_history_items_match;
pub(crate) use retained_capture::PendingRequestCapture;

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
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
use codex_login::auth_env_telemetry::AuthEnvTelemetry;
use codex_login::auth_env_telemetry::collect_auth_env_telemetry;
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
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use codex_protocol::protocol::SessionSource;
use codex_turn_timing::TurnTimingGuard;
use codex_turn_timing::TurnTimingState;
use http::HeaderMap as ApiHeaderMap;
use http::HeaderValue;
use request_measurements::LogicalInputMeasurementCache;
use request_measurements::ModelRequestMeasurements;
use request_measurements::PromptContextBaseline;
use retained_capture::RetainedRequestCaptureSink;
use tokio::sync::oneshot;
use tokio_util::task::AbortOnDropHandle;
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

pub fn request_effort_for_model(
    model_info: &ModelInfo,
    effort: Option<ReasoningEffortConfig>,
) -> Option<ReasoningEffortConfig> {
    effort
        .or_else(|| model_info.default_reasoning_level.clone())
        .and_then(|effort| {
            if !matches!(
                effort,
                ReasoningEffortConfig::Ultra | ReasoningEffortConfig::Max
            ) {
                return Some(effort);
            }
            let supported = &model_info.supported_reasoning_levels;
            if effort == ReasoningEffortConfig::Ultra
                && let Some(preferred) = &model_info.multi_agent_reasoning_effort
                && *preferred != ReasoningEffortConfig::Ultra
                && supported.iter().any(|level| level.effort == ReasoningEffortConfig::Ultra)
                && supported.iter().any(|level| &level.effort == preferred)
            {
                return Some(preferred.clone());
            }
            // Ultra otherwise falls back to Max. Older catalogs stop at xhigh;
            // do not send an unsupported Max merely because a preset requested it.
            if supported.is_empty()
                || supported.iter().any(|level| {
                    matches!(
                        level.effort,
                        ReasoningEffortConfig::Ultra | ReasoningEffortConfig::Max
                    )
                })
            {
                return Some(ReasoningEffortConfig::Max);
            }
            [
                ReasoningEffortConfig::XHigh,
                ReasoningEffortConfig::High,
                ReasoningEffortConfig::Medium,
                ReasoningEffortConfig::Low,
                ReasoningEffortConfig::Minimal,
                ReasoningEffortConfig::None,
            ]
            .into_iter()
            .find(|candidate| supported.iter().any(|level| &level.effort == candidate))
            .or_else(|| model_info.default_reasoning_level.clone())
        })
}

/// Validate the requested wire effort against the selected provider record.
pub fn validate_request_effort_for_model(
    model: &ModelInfo,
    effort: Option<&ReasoningEffortConfig>,
) -> std::result::Result<(), String> {
    let Some(effort) = effort else {
        return Ok(());
    };
    // An empty list may still advertise a specific default. Inheritance
    // and an implicit selection both send that same normalized wire value.
    if model.supported_reasoning_levels.is_empty()
        && request_effort_for_model(model, None).as_ref() == Some(effort)
    {
        return Ok(());
    }
    validate_reasoning_effort(&model.slug, &model.supported_reasoning_levels, effort)
}

pub fn validate_reasoning_effort(
    model: &str,
    supported: &[codex_protocol::openai_models::ReasoningEffortPreset],
    effort: &ReasoningEffortConfig,
) -> std::result::Result<(), String> {
    if supported.iter().any(|level| {
        &level.effort == effort
            || (*effort == ReasoningEffortConfig::Max
                && level.effort == ReasoningEffortConfig::Ultra)
    }) {
        return Ok(());
    }
    let choices = if supported.is_empty() {
        "none advertised; leave effort unset".to_string()
    } else {
        supported
            .iter()
            .map(|level| level.effort.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    Err(format!(
        "Reasoning effort `{effort}` is not supported for model `{model}`. Supported reasoning efforts: {choices}. Update model_reasoning_effort or the turn reasoning setting."
    ))
}

/// Session-scoped state shared by all [`ModelClient`] clones.
///
/// This is intentionally kept minimal so `ModelClient` does not need to hold a full `Config`. Most
/// configuration is per turn and is passed explicitly to streaming/unary methods.
#[derive(Debug)]
struct ModelClientState {
    thread_id: ThreadId,
    provider: SharedModelProvider,
    auth_env_telemetry: AuthEnvTelemetry,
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
}

#[derive(Debug, Default)]
struct PromptContextMeasurements {
    baseline: Option<PromptContextBaseline>,
    /// Last admitted comparison-eligible completion and its request-time authority.
    latest_cache_comparison: Option<([u8; 32], String)>,
    last_cache_receipt: Option<CacheReceipt>,
    latest_attempt: Option<String>,
    predecessor: Option<oneshot::Receiver<Option<PromptContextBaseline>>>,
}

#[derive(Debug)]
struct CacheReceipt {
    completed: Instant,
    connection: String,
    responses: u64,
    input: Option<i64>,
    cached: Option<i64>,
    incremental: bool,
}

impl CacheReceipt {
    // Observational bands, not a provider TTL or proof of a hit.
    fn forecast(&self, incremental: bool) -> &'static str {
        let idle = self.completed.elapsed().as_secs();
        if idle > 65 * 60 {
            "cold"
        } else if !incremental {
            "replay"
        } else if idle < 30 * 60 && self.input.is_some_and(|n| n > 0) {
            "warm"
        } else {
            "unknown"
        }
    }
}

struct CacheComparisonCompletion {
    scope: [u8; 32],
    owner: Arc<StdMutex<PromptContextMeasurements>>,
    connection: String,
    incremental: bool,
}

impl PromptContextMeasurements {
    fn begin(&mut self, physical_attempt_id: String) -> PromptContextMeasurementDispatch {
        let (sender, receiver) = oneshot::channel();
        let predecessor = self.predecessor.replace(receiver);
        self.latest_attempt = Some(physical_attempt_id.clone());
        PromptContextMeasurementDispatch {
            physical_attempt_id,
            predecessor,
            initial_baseline: self.baseline.clone(),
            sender,
        }
    }
}

struct PromptContextMeasurementDispatch {
    physical_attempt_id: String,
    predecessor: Option<oneshot::Receiver<Option<PromptContextBaseline>>>,
    initial_baseline: Option<PromptContextBaseline>,
    sender: oneshot::Sender<Option<PromptContextBaseline>>,
}

impl PromptContextMeasurementDispatch {
    async fn compare_and_publish(
        self,
        owner: &StdMutex<PromptContextMeasurements>,
        measurements: &mut ModelRequestMeasurements,
        prompt_cache_key: Option<&str>,
    ) {
        let baseline = measurements
            .compare_after_predecessor(
                self.predecessor,
                self.initial_baseline,
                prompt_cache_key,
            )
            .await;
        {
            let mut owner = owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if owner.latest_attempt.as_deref() == Some(self.physical_attempt_id.as_str()) {
                owner.baseline = baseline.clone();
            }
        }
        // Cancellation or skipped diagnostics drop this sender, making the next
        // comparison unavailable rather than reusing an unrelated older baseline.
        let _ = self.sender.send(baseline);
    }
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
    expected_managed_auth_epoch: Option<u64>,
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
    pending_websocket_preconnect: Option<AbortOnDropHandle<Result<Option<WebsocketSession>>>>,
    /// The pending dial is a recovery-backoff prewarm: dispatch adopts only an already
    /// connected socket and otherwise connects exactly as it would without the prewarm.
    pending_websocket_preconnect_opportunistic: bool,
    preconnect_failure_setup: Option<Arc<StdMutex<Option<WebsocketSetupFingerprint>>>>,
    failed_websocket_setup: Option<WebsocketSetupFingerprint>,
    dispatched_account: Option<crate::account_identity::AccountChangeIdentity>,
    // This stream-open result only; never search older turn entries for a source.
    stream_retry_source: Option<ResponseAttemptIdentity>,
    preconnect_failure_credit: bool,
    prepared_startup_websocket_attempt: Option<PreparedStartupWebsocketAttempt>,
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
    /// This is an `OnceLock` that stores the turn state value received from the server
    /// on turn start via the `x-codex-turn-state` response header. Once set, this value
    /// should be sent back to the server in the `x-codex-turn-state` request header for
    /// all subsequent requests within the same turn to maintain sticky routing.
    ///
    /// This is a contract between the client and server: we receive it at turn start,
    /// keep sending it unchanged between turn requests (e.g., for retries, incremental
    /// appends, or continuation requests), and must not send it between different turns.
    turn_state: Arc<OnceLock<String>>,
    predecessor_repair_affinity: Option<PredecessorRepairAffinity>,
}

struct PredecessorRepairAffinity {
    setup: WebsocketSetupFingerprint,
    model: String,
    turn_state: String,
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
    last_response_from_untraced_warmup: bool,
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

struct PreparedStartupWebsocketAttempt {
    client_setup: CurrentClientSetup,
    transport_readiness_guard: Option<TurnTimingGuard>,
    request_transformation_guard: Option<TurnTimingGuard>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartupPrewarmClaim {
    ResponseChain,
    TransportOnly,
    Rejected,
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
        self.last_response_from_untraced_warmup = false;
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
        let auth_env_telemetry = collect_auth_env_telemetry();
        Self {
            state: Arc::new(ModelClientState {
                thread_id,
                provider: model_provider,
                auth_env_telemetry,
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
            }),
            expected_managed_auth_epoch: None,
            http_client_factory,
            models_manager: None,
        }
    }

    pub fn with_models_manager(mut self, manager: SharedModelsManager) -> Self {
        self.models_manager = Some(manager);
        self
    }

    /// Pin auxiliary work to its admitted managed identity. Provider-owned auth
    /// does not use this fence. Same-identity credential refresh remains allowed.
    pub fn with_expected_managed_auth_epoch(mut self, epoch: Option<u64>) -> Self {
        self.expected_managed_auth_epoch = epoch;
        self
    }

    fn check_expected_managed_auth_epoch(&self) -> Result<()> {
        if let Some(epoch) = self.expected_managed_auth_epoch {
            let manager = self.state.provider.auth_manager().ok_or_else(|| {
                std::io::Error::other("admitted managed model route has no authentication manager")
            })?;
            manager.check_auth_load()?;
            manager.with_policy_auth_epoch(epoch, || ())?;
        }
        Ok(())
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
        self.check_expected_managed_auth_epoch()?;
        let setup = self
            .state
            .provider
            .resolve_client_setup()
            .await?;
        // Setup can await login/refresh. Do not publish results for a new
        // identity; an accepted managed setup also carries its epoch at send.
        self.check_expected_managed_auth_epoch()?;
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
