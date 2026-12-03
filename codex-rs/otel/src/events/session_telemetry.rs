use crate::TelemetryAuthMode;
use crate::ToolDecisionSource;
use crate::events::shared::log_and_trace_event;
use crate::events::shared::log_event;
use crate::events::shared::trace_event;
use crate::events::websocket_telemetry::EventKind;
use crate::metrics::API_CALL_COUNT_METRIC;
use crate::metrics::API_CALL_DURATION_METRIC;
use crate::metrics::MetricTags;
use crate::metrics::MetricsClient;
use crate::metrics::MetricsConfig;
use crate::metrics::MetricsError;
use crate::metrics::PLUGIN_INSTALL_ELICITATION_SENT_METRIC;
use crate::metrics::PLUGIN_INSTALL_SUGGESTION_METRIC;
use crate::metrics::RESPONSES_API_ENGINE_IAPI_TBT_DURATION_METRIC;
use crate::metrics::RESPONSES_API_ENGINE_IAPI_TTFT_DURATION_METRIC;
use crate::metrics::RESPONSES_API_ENGINE_SERVICE_TBT_DURATION_METRIC;
use crate::metrics::RESPONSES_API_ENGINE_SERVICE_TTFT_DURATION_METRIC;
use crate::metrics::RESPONSES_API_INFERENCE_TIME_DURATION_METRIC;
use crate::metrics::RESPONSES_API_OVERHEAD_DURATION_METRIC;
use crate::metrics::Result as MetricsResult;
use crate::metrics::SSE_EVENT_COUNT_METRIC;
use crate::metrics::SSE_EVENT_DURATION_METRIC;
use crate::metrics::SSE_PHASE_DURATION_METRIC;
use crate::metrics::STARTUP_PHASE_DURATION_METRIC;
use crate::metrics::SessionMetricTagValues;
use crate::metrics::TOOL_CALL_COUNT_METRIC;
use crate::metrics::TOOL_CALL_DURATION_METRIC;
use crate::metrics::TRANSPORT_PHASE_DURATION_METRIC;
use crate::metrics::TURN_TTFT_DURATION_METRIC;
use crate::metrics::WEBSOCKET_EVENT_COUNT_METRIC;
use crate::metrics::WEBSOCKET_EVENT_DURATION_METRIC;
use crate::metrics::WEBSOCKET_REQUEST_COUNT_METRIC;
use crate::metrics::WEBSOCKET_REQUEST_DURATION_METRIC;
use crate::metrics::runtime_metrics::RuntimeMetricsSummary;
use crate::metrics::timer::Timer;
use crate::provider::OtelProvider;
use crate::sanitize_metric_tag_value;
use codex_api::AgentIdentityTelemetry;
use codex_api::ApiError;
use codex_api::ResponseEvent;
use codex_http_client::HttpError;
use codex_http_client::HttpResponse;
use codex_protocol::ThreadId;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::protocol::SandboxPolicy;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::user_input::UserInput;
use eventsource_stream::Event as StreamEvent;
use eventsource_stream::EventStreamError as StreamError;
use opentelemetry::KeyValue;
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use std::borrow::Cow;
use std::future::Future;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;
use tokio::time::error::Elapsed;
use tracing::Span;

const SSE_UNKNOWN_KIND: &str = "unknown";
const WEBSOCKET_UNKNOWN_KIND: &str = "unknown";
pub(super) const RESPONSES_API_OVERHEAD_FIELD: &str =
    "responses_duration_excl_engine_and_client_tool_time_ms";
pub(super) const RESPONSES_API_INFERENCE_FIELD: &str = "engine_service_total_ms";
pub(super) const RESPONSES_API_ENGINE_IAPI_TTFT_FIELD: &str = "engine_iapi_ttft_total_ms";
pub(super) const RESPONSES_API_ENGINE_SERVICE_TTFT_FIELD: &str = "engine_service_ttft_total_ms";
pub(super) const RESPONSES_API_ENGINE_IAPI_TBT_FIELD: &str =
    "engine_iapi_tbt_across_engine_calls_ms";
pub(super) const RESPONSES_API_ENGINE_SERVICE_TBT_FIELD: &str =
    "engine_service_tbt_across_engine_calls_ms";

pub(super) const RESPONSES_API_TIMING_METRICS: [(&str, &str); 6] = [
    (RESPONSES_API_OVERHEAD_FIELD, RESPONSES_API_OVERHEAD_DURATION_METRIC),
    (RESPONSES_API_INFERENCE_FIELD, RESPONSES_API_INFERENCE_TIME_DURATION_METRIC),
    (RESPONSES_API_ENGINE_IAPI_TTFT_FIELD, RESPONSES_API_ENGINE_IAPI_TTFT_DURATION_METRIC),
    (RESPONSES_API_ENGINE_SERVICE_TTFT_FIELD, RESPONSES_API_ENGINE_SERVICE_TTFT_DURATION_METRIC),
    (RESPONSES_API_ENGINE_IAPI_TBT_FIELD, RESPONSES_API_ENGINE_IAPI_TBT_DURATION_METRIC),
    (RESPONSES_API_ENGINE_SERVICE_TBT_FIELD, RESPONSES_API_ENGINE_SERVICE_TBT_DURATION_METRIC),
];

/// Output dimensions recorded by tool-result events; the body is not retained.
#[derive(Clone, Copy, Debug)]
pub struct ToolResultOutputStats {
    pub utf8_bytes: usize,
    pub line_count: usize,
}

#[derive(Default)]
struct OutputDimensionWriter {
    utf8_bytes: usize,
    newlines: usize,
    ends_with_newline: bool,
}

impl std::fmt::Write for OutputDimensionWriter {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        self.utf8_bytes += text.len();
        self.newlines += text.bytes().filter(|byte| *byte == b'\n').count();
        if !text.is_empty() {
            self.ends_with_newline = text.ends_with('\n');
        }
        Ok(())
    }
}

impl ToolResultOutputStats {
    fn from_display(error: &impl std::fmt::Display) -> Self {
        let mut writer = OutputDimensionWriter::default();
        std::fmt::write(&mut writer, format_args!("{error}"))
            .expect("Display returned an error while collecting tool result dimensions");
        Self {
            utf8_bytes: writer.utf8_bytes,
            line_count: writer.newlines
                + usize::from(writer.utf8_bytes != 0 && !writer.ends_with_newline),
        }
    }
}

impl From<&str> for ToolResultOutputStats {
    fn from(output: &str) -> Self {
        Self {
            utf8_bytes: output.len(),
            line_count: output.lines().count(),
        }
    }
}

impl From<String> for ToolResultOutputStats {
    fn from(output: String) -> Self {
        Self::from(output.as_str())
    }
}

impl From<(usize, usize)> for ToolResultOutputStats {
    fn from((utf8_bytes, line_count): (usize, usize)) -> Self {
        Self { utf8_bytes, line_count }
    }
}

struct PendingObservation<F: FnOnce(Duration)> {
    started: Instant,
    abandoned: Option<F>,
}

impl<F: FnOnce(Duration)> PendingObservation<F> {
    fn new(abandoned: F) -> Self {
        Self {
            started: Instant::now(),
            abandoned: Some(abandoned),
        }
    }
    fn finish(mut self) -> Duration {
        self.abandoned = None;
        self.started.elapsed()
    }
}

impl<F: FnOnce(Duration)> Drop for PendingObservation<F> {
    fn drop(&mut self) {
        if let Some(abandoned) = self.abandoned.take() {
            abandoned(self.started.elapsed());
        }
    }
}

fn trace_field_value<'a>(fields: &'a [(&str, &str)], key: &str) -> Option<&'a str> {
    fields
        .iter()
        .find_map(|(field_key, value)| (*field_key == key).then_some(*value))
}

enum ApiRequestErrorDetail<'a> {
    Message(&'a str),
    Http(&'a HttpError),
}

impl<'a> ApiRequestErrorDetail<'a> {
    fn message(&self) -> Cow<'a, str> {
        match self {
            Self::Message(message) => Cow::Borrowed(message),
            Self::Http(error) => Cow::Owned(error.to_string()),
        }
    }
}

fn tool_result_events_enabled() -> bool {
    tracing::enabled!(
        target: crate::targets::OTEL_LOG_ONLY_TARGET,
        tracing::Level::INFO
    ) || tracing::enabled!(
        target: crate::targets::OTEL_TRACE_SAFE_TARGET,
        tracing::Level::INFO
    )
}

#[derive(Debug, PartialEq, Eq)]
struct UserPromptSummary {
    prompt: Option<String>,
    prompt_length: usize,
    text_input_count: usize,
    image_input_count: usize,
    local_image_input_count: usize,
}

fn summarize_user_prompt(items: &[UserInput], include_prompt: bool) -> UserPromptSummary {
    let mut summary = UserPromptSummary {
        prompt: include_prompt.then(|| {
            let bytes = items
                .iter()
                .filter_map(|item| match item {
                    UserInput::Text { text, .. } => Some(text.len()),
                    _ => None,
                })
                .sum();
            String::with_capacity(bytes)
        }),
        prompt_length: 0,
        text_input_count: 0,
        image_input_count: 0,
        local_image_input_count: 0,
    };

    for item in items {
        match item {
            UserInput::Text { text, .. } => {
                summary.prompt_length += text.chars().count();
                summary.text_input_count += 1;
                if let Some(prompt) = &mut summary.prompt {
                    prompt.push_str(text);
                }
            }
            UserInput::Image { .. } => summary.image_input_count += 1,
            UserInput::LocalImage { .. } => summary.local_image_input_count += 1,
            _ => {}
        }
    }

    summary
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthEnvTelemetryMetadata {
    pub openai_api_key_env_present: bool,
    pub codex_api_key_env_present: bool,
    pub codex_api_key_env_enabled: bool,
    pub provider_env_key_name: Option<String>,
    pub provider_env_key_present: Option<bool>,
    pub refresh_token_url_override_present: bool,
}

#[derive(Debug, Clone)]
pub struct SessionTelemetryMetadata {
    pub(crate) conversation_id: ThreadId,
    pub(crate) auth_mode: Option<String>,
    pub(crate) auth_env: AuthEnvTelemetryMetadata,
    pub(crate) account_id: Option<String>,
    pub(crate) account_email: Option<String>,
    pub(crate) originator: String,
    pub(crate) service_name: Option<String>,
    /// Bounded metric tag value; see [`session_source_metric_tag`].
    pub(crate) session_source: String,
    pub(crate) model: String,
    /// Tag-safe form of `model`, so provider model names such as `gpt-oss:20b` do not fail
    /// every metric's tag validation.
    pub(crate) metrics_model: String,
    pub(crate) slug: String,
    pub(crate) model_reasoning_effort: Option<String>,
    pub(crate) log_user_prompts: bool,
    pub(crate) app_version: &'static str,
    pub(crate) terminal_type: String,
}

#[derive(Debug, Clone)]
pub struct SessionTelemetry {
    pub(crate) metadata: SessionTelemetryMetadata,
    pub(crate) metrics: Option<MetricsClient>,
    metrics_use_metadata_tags: bool,
    metrics_base: OnceLock<Arc<[KeyValue]>>,
}

/// Privacy-safe, completed measurements for one physical model request.
///
/// This is deliberately an allowlist: it contains no prompt-bearing values, endpoints, errors, or
/// arbitrary attributes. Times are elapsed microseconds from the process-local attempt start; an
/// `Instant` is never stored or serialized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelAttemptRetryReason {
    None,
    Unauthorized,
}

impl ModelAttemptRetryReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Unauthorized => "unauthorized",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelAttemptOutcome {
    Success,
    Failed,
    Cancelled,
}

impl ModelAttemptOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelAttemptRequestKind {
    Initial,
    Continuation,
}

impl ModelAttemptRequestKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::Continuation => "continuation",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelAttemptTransport {
    ResponsesHttp,
    ResponsesWebsocket,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ModelAttemptProviderBaseline {
    ExactPrefixInherited,
    FreshFullReplay,
    #[default]
    StatelessFull,
    FailOpenStaleRetained,
}

impl ModelAttemptProviderBaseline {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExactPrefixInherited => "exact_prefix_inherited",
            Self::FreshFullReplay => "fresh_full_replay",
            Self::StatelessFull => "stateless_full",
            Self::FailOpenStaleRetained => "fail_open_stale_retained",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelContextComponentTelemetry {
    pub sampling_request_id: String,
    pub attempt_id: String,
    pub retry_index: u32,
    pub kind: String,
    pub contract_version: u16,
    pub semantic_id: String,
    pub content_hash: String,
    pub serialized_bytes: u64,
    pub approx_tokens: i64,
    pub active: bool,
    pub disposition: String,
    pub local_reused: bool,
    pub baseline_generation: Option<u64>,
    pub provider_baseline: ModelAttemptProviderBaseline,
    pub previous_response_id_present: bool,
    pub local_projection_policy_active: bool,
    pub fresh_response_id_established: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ModelPromptContextCategoryTelemetry {
    pub category: String,
    pub serialized_bytes: u64,
    pub approx_tokens: u64,
    pub sha256: String,
    pub unchanged_from_previous_request: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ModelToolResultTelemetry {
    /// Position in the full logical input, not an incremental wire suffix.
    pub input_index: usize,
    pub kind: &'static str,
    /// Originating outer tool from the logical input. Missing or conflicting
    /// call identities stay unknown; nested Code Mode sources are not inferred.
    pub tool_name: Option<String>,
    pub tool_namespace: Option<String>,
    pub call_id_sha256: String,
    pub representation_sha256: String,
    pub serialized_bytes: u64,
    /// Same byte/image heuristic as the prompt categories; not provider usage.
    pub estimated_tokens: u64,
    /// o200k estimate of the final serialized item, including its envelope.
    /// Unavailable for image/encrypted payloads, never a per-result bill.
    pub tokenizer_estimate: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ModelToolSchemaTelemetry {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    pub serialized_bytes: u64,
    pub approx_tokens: u64,
    pub selected_by_model: bool,
}

impl ModelAttemptTransport {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ResponsesHttp => "responses_http",
            Self::ResponsesWebsocket => "responses_websocket",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelAttemptTelemetry {
    /// Details are optional enrichment, not another physical attempt receipt.
    pub details_only: bool,
    pub diagnostics_available: bool,
    pub clock_id: String,
    pub attempt_started_us: u64,
    pub turn_id: Option<String>,
    pub generation_index: Option<u32>,
    pub generation_purpose: Option<String>,
    pub generation_disposition: Option<String>,
    pub relevant_state_fingerprint: Option<String>,
    pub sampling_request_id: String,
    pub attempt_id: String,
    /// Transport/auth retry ordinal only. Outer sampling recovery is a separate
    /// episode, not a continuation inferred from this counter.
    pub retry_index: u32,
    pub retry_reason: ModelAttemptRetryReason,
    pub outcome: ModelAttemptOutcome,
    pub request_kind: ModelAttemptRequestKind,
    pub transport: ModelAttemptTransport,
    pub connection_reused: Option<bool>,
    pub baseline_generation: Option<u64>,
    pub provider_baseline: ModelAttemptProviderBaseline,
    pub previous_response_id_present: bool,
    pub local_projection_policy_active: bool,
    pub fresh_response_id_established: bool,
    pub input_tokens: Option<i64>,
    pub cached_input_tokens: Option<i64>,
    pub uncached_input_tokens: Option<i64>,
    pub response_id: Option<String>,
    pub output_tokens: Option<i64>,
    pub reasoning_output_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    pub tool_token_count: i64,
    pub wire_request_bytes: u64,
    pub logical_request_bytes: u64,
    pub base_instructions_bytes: u64,
    pub tool_schemas_bytes: u64,
    pub conversation_history_bytes: u64,
    pub current_input_bytes: u64,
    pub repository_context_bytes: u64,
    pub skills_bytes: u64,
    pub other_injected_context_bytes: u64,
    pub envelope_overhead_bytes: u64,
    pub reconciliation_residual_bytes: i64,
    pub prompt_context_categories: Vec<ModelPromptContextCategoryTelemetry>,
    pub producer_selected_context_tokens: u64,
    pub producer_selected_context_density_bps: u32,
    pub observed_selected_tool_schema_tokens: u64,
    pub operational_relevance_proxy_tokens: u64,
    pub operational_relevance_proxy_density_bps: u32,
    pub tool_schema_breakdown: Vec<ModelToolSchemaTelemetry>,
    pub tool_result_attribution: Vec<ModelToolResultTelemetry>,
    pub full_prompt_estimated_tokens: u64,
    pub fixed_prefix_reuse_eligible: bool,
    pub logical_context_tokens: i64,
    pub active_component_bytes: u64,
    pub local_constructed_bytes: u64,
    pub local_reused_bytes: u64,
    pub local_component_reuse_count: u64,
    pub request_construction_us: u64,
    /// Admission before dispatch: the turn's sampling gate plus its pre-dispatch
    /// persistence and rollout flush, and any WebSocket dispatch-queue wait. Not
    /// pure queueing; turn timing attributes the persistence share separately.
    pub queue_us: u64,
    /// Includes failed safe pre-dispatch HTTP tries and their retry backoff.
    pub connection_setup_us: u64,
    /// `connection_setup_us` plus dispatch-ready to `stream_established_us`; inherits
    /// that boundary's transport-specific meaning.
    pub transport_us: Option<u64>,
    /// The try that actually dispatched; earlier failed safe tries are setup.
    pub dispatch_ready_us: Option<u64>,
    /// HTTP: response headers received, so it includes the provider's acceptance
    /// round trip. WebSocket: request frame written; that round trip lands before
    /// `first_provider_event_us`. Never later than the first provider event.
    pub stream_established_us: Option<u64>,
    /// First decoded transport body event, not HTTP response headers.
    pub first_provider_event_us: Option<u64>,
    pub first_model_output_us: Option<u64>,
    pub first_actionable_output_us: Option<u64>,
    /// Pre-filter arrival at the internal response queue. Actual post-filter
    /// publication is recorded by codex.model_output_published; neither is UI rendering.
    pub first_visible_output_us: Option<u64>,
    /// Versioned content-free chunk summary; absent before stream observation.
    pub stream_delivery_json: Option<String>,
    pub completed_us: u64,
}

/// Passive enrichment of existing phase records; never a separate log/metric.
/// IDs identify the enclosing API attempt; the phase's `attempt` field identifies
/// its lower HTTP retry. All timestamps use protocol::timing's process domain.
pub struct ResponseStartTelemetry<'a> {
    pub sampling_request_id: Option<&'a str>,
    pub physical_attempt_id: Option<&'a str>,
    pub provider_request_id: Option<&'a str>,
    pub request_send_started_ns: Option<u64>,
    pub response_headers_received_ns: Option<u64>,
    pub first_response_body_byte_ns: Option<u64>,
    /// Value of openai-processing-ms, not a server inference/queue partition.
    pub provider_processing_us: Option<u64>,
}

impl<'a> ResponseStartTelemetry<'a> {
    pub fn from_transport_timing(
        timing: &codex_http_client::TransportTiming,
        sampling_request_id: Option<&'a str>,
        physical_attempt_id: Option<&'a str>,
        provider_request_id: Option<&'a str>,
    ) -> Self {
        fn timestamp(at: Option<std::time::Instant>) -> Option<u64> {
            u64::try_from(codex_protocol::timing::process_monotonic_ns_at(at?)?).ok()
        }
        Self {
            sampling_request_id,
            physical_attempt_id,
            provider_request_id,
            request_send_started_ns: timestamp(timing.send_started_at),
            response_headers_received_ns: timestamp(timing.response_headers_at),
            first_response_body_byte_ns: timestamp(timing.first_response_body_byte_at),
            provider_processing_us: None,
        }
    }
}

fn signed_u64_difference(lhs: u64, rhs: u64) -> i64 {
    i128::from(lhs)
        .saturating_sub(i128::from(rhs))
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn signed_i64_u64_difference(lhs: i64, rhs: u64) -> i64 {
    i128::from(lhs)
        .saturating_sub(i128::from(rhs))
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// Accept only short normalized telemetry identifiers. URL/path delimiters and whitespace are
/// deliberately excluded so endpoints and arbitrary configuration strings cannot enter this
/// event through categorical fields.
fn normalized_model_attempt_label(value: &str) -> Option<&str> {
    (!value.is_empty()
        && value.len() <= 96
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')))
    .then_some(value)
}

/// Model identifiers may have a bounded namespace or variant separated by a colon.
fn normalized_model_attempt_model(value: &str) -> Option<&str> {
    if let Some((model, variant)) = value.split_once(':') {
        (value.len() <= 96
            && normalized_model_attempt_label(model).is_some()
            && normalized_model_attempt_label(variant).is_some())
        .then_some(value)
    } else {
        normalized_model_attempt_label(value)
    }
}

fn phase_duration_us(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

/// Metric tags must stay low-cardinality: a spawned agent's display form embeds its parent
/// thread id, so tag it by kind and depth only.
fn session_source_metric_tag(session_source: &SessionSource) -> String {
    let tag = match session_source {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn { depth, .. }) => {
            format!("subagent_thread_spawn_d{depth}")
        }
        source => source.to_string(),
    };
    sanitize_metric_tag_value(&tag)
}

fn normalized_context_component_hash(value: &str) -> Option<&str> {
    (value.len() == 24 && value.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(value)
}

fn normalized_context_component_semantic_id(value: &str) -> Option<&str> {
    // kind (96), separators (2), v + u16 (6), and hash (24).
    if value.len() > 128 {
        return None;
    }
    let mut parts = value.split(':');
    let (Some(kind), Some(version), Some(hash), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    (normalized_model_attempt_label(kind).is_some()
        && version.strip_prefix('v').is_some_and(|digits| {
            !digits.is_empty()
                && digits.len() <= 5
                && digits.bytes().all(|byte| byte.is_ascii_digit())
                && digits.parse::<u16>().is_ok()
        })
        && normalized_context_component_hash(hash).is_some())
    .then_some(value)
}

impl SessionTelemetry {
    pub fn conversation_id(&self) -> ThreadId {
        self.metadata.conversation_id
    }

    pub fn with_auth_env(mut self, auth_env: AuthEnvTelemetryMetadata) -> Self {
        self.metadata.auth_env = auth_env;
        self
    }

    pub fn with_model(mut self, model: &str, slug: &str) -> Self {
        self.metadata.model = model.to_owned();
        self.metadata.metrics_model = sanitize_metric_tag_value(model);
        self.metadata.slug = slug.to_owned();
        self.metrics_base.take();
        self
    }

    pub fn with_inference_request(
        mut self,
        model_reasoning_effort: Option<&ReasoningEffort>,
    ) -> Self {
        self.metadata.model_reasoning_effort = model_reasoning_effort.map(ToString::to_string);
        self
    }

    pub fn with_metrics_service_name(mut self, service_name: &str) -> Self {
        self.metadata.service_name = Some(sanitize_metric_tag_value(service_name));
        self.metrics_base.take();
        self
    }

    pub fn with_metrics(mut self, metrics: MetricsClient) -> Self {
        self.metrics = Some(metrics);
        self.metrics_use_metadata_tags = true;
        self.metrics_base.take();
        self
    }

    pub fn with_metrics_without_metadata_tags(mut self, metrics: MetricsClient) -> Self {
        self.metrics = Some(metrics);
        self.metrics_use_metadata_tags = false;
        self.metrics_base.take();
        self
    }

    pub fn with_metrics_config(self, config: MetricsConfig) -> MetricsResult<Self> {
        let metrics = MetricsClient::new(config)?;
        Ok(self.with_metrics(metrics))
    }

    pub fn with_provider_metrics(mut self, provider: &OtelProvider) -> Self {
        self.metrics = provider.metrics().cloned();
        self.metrics_use_metadata_tags = true;
        self.metrics_base.take();
        self
    }

    pub fn counter(&self, name: &str, inc: i64, tags: &[(&str, &str)]) {
        let res: MetricsResult<()> = (|| {
            let Some(metrics) = &self.metrics else {
                return Ok(());
            };

            let tags = self.metric_tags(metrics, tags)?;
            metrics.counter_with_tags(name, inc, tags)
        })();

        if let Err(e) = res {
            tracing::warn!("metrics counter [{name}] failed: {e}");
        }
    }

    /// Record through the floating-point histogram; large integers may round.
    pub fn histogram(&self, name: &str, value: i64, tags: &[(&str, &str)]) {
        let res: MetricsResult<()> = (|| {
            let Some(metrics) = &self.metrics else {
                return Ok(());
            };

            let tags = self.metric_tags(metrics, tags)?;
            metrics.histogram_with_tags(name, value, tags)
        })();

        if let Err(e) = res {
            tracing::warn!("metrics histogram [{name}] failed: {e}");
        }
    }

    pub fn record_duration(&self, name: &str, duration: Duration, tags: &[(&str, &str)]) {
        let res: MetricsResult<()> = (|| {
            let Some(metrics) = &self.metrics else {
                return Ok(());
            };

            let tags = self.metric_tags(metrics, tags)?;
            metrics.record_duration_with_tags(name, duration, tags)
        })();

        if let Err(e) = res {
            tracing::warn!("metrics duration [{name}] failed: {e}");
        }
    }

    fn record_count_and_duration(
        &self,
        count_name: &str,
        duration_name: &str,
        inc: i64,
        duration: Duration,
        tags: &[(&str, &str)],
    ) {
        let res: MetricsResult<()> = (|| {
            let Some(metrics) = &self.metrics else {
                return Ok(());
            };

            let tags = self.metric_tags(metrics, tags)?;
            metrics.record_count_and_duration_with_tags(count_name, duration_name, inc, duration, tags)
        })();

        if let Err(e) = res {
            tracing::warn!("paired metrics [{count_name}, {duration_name}] failed: {e}");
        }
    }

    /// Records a coarse startup phase for production latency breakdowns.
    pub fn record_startup_phase(
        &self,
        phase: &'static str,
        duration: Duration,
        status: Option<&'static str>,
    ) {
        let tags = match status {
            Some(status) => vec![("phase", phase), ("status", status)],
            None => vec![("phase", phase)],
        };
        self.record_duration(STARTUP_PHASE_DURATION_METRIC, duration, &tags);
        log_and_trace_event!(
            self,
            common: {
                event.name = "codex.startup_phase",
                startup.phase = phase,
                startup.status = status,
                duration_ms = %duration.as_millis(),
            },
            log: {},
            trace: {},
        );
    }

    /// v2: first nonempty decoded model content, not a header or publication.
    pub fn record_turn_ttft(&self, duration: Duration) {
        self.record_duration(TURN_TTFT_DURATION_METRIC, duration, &[("semantics", "decoded_content_v2")]);
        log_and_trace_event!(
            self,
            common: {
                event.name = "codex.turn_ttft",
                semantics_version = 2_u64,
                duration_ms = %duration.as_millis(),
            },
            log: {},
            trace: {},
        );
    }

    /// Records the moment a plugin or connector install elicitation is dispatched.
    pub fn record_plugin_install_elicitation_sent(
        &self,
        tool_type: &str,
        tool_id: &str,
        tool_name: &str,
    ) {
        self.counter(
            PLUGIN_INSTALL_ELICITATION_SENT_METRIC,
            /*inc*/ 1,
            &[("tool_type", tool_type)],
        );
        log_and_trace_event!(
            self,
            common: {
                event.name = "codex.plugin_install_elicitation_sent",
                plugin_install.tool_type = tool_type,
                plugin_install.tool_id = tool_id,
                plugin_install.tool_name = tool_name,
            },
            log: {},
            trace: {},
        );
    }

    /// Records the outcome of a surfaced plugin or connector install suggestion.
    pub fn record_plugin_install_suggestion(
        &self,
        tool_type: &str,
        tool_id: &str,
        tool_name: &str,
        response_action: &str,
        user_confirmed: bool,
        completed: bool,
    ) {
        let completed_tag = if completed { "true" } else { "false" };
        self.counter(
            PLUGIN_INSTALL_SUGGESTION_METRIC,
            /*inc*/ 1,
            &[
                ("tool_type", tool_type),
                ("response_action", response_action),
                ("completed", completed_tag),
            ],
        );
        log_and_trace_event!(
            self,
            common: {
                event.name = "codex.plugin_install_suggestion",
                plugin_install.tool_type = tool_type,
                plugin_install.tool_id = tool_id,
                plugin_install.tool_name = tool_name,
                plugin_install.response_action = response_action,
                plugin_install.user_confirmed = user_confirmed,
                plugin_install.completed = completed,
            },
            log: {},
            trace: {},
        );
    }

    pub fn start_timer(&self, name: &str, tags: &[(&str, &str)]) -> Result<Timer, MetricsError> {
        let Some(metrics) = &self.metrics else {
            return Err(MetricsError::ExporterDisabled);
        };
        let tags = self.tags_with_metadata(tags)?;
        metrics.start_timer(name, &tags)
    }

    /// Drain this client's delta reader. With global metrics this is process-wide,
    /// not a per-session snapshot; only the interval owner should collect it.
    pub fn snapshot_metrics(&self) -> MetricsResult<ResourceMetrics> {
        let Some(metrics) = &self.metrics else {
            return Err(MetricsError::ExporterDisabled);
        };
        metrics.snapshot()
    }

    /// Collect and discard the shared interval. Calling this on a global client
    /// also discards observations recorded by other sessions during that interval.
    pub fn reset_runtime_metrics(&self) {
        if self.metrics.is_none() {
            return;
        }
        if let Err(err) = self.snapshot_metrics() {
            tracing::debug!("runtime metrics reset skipped: {err}");
        }
    }

    /// Collect unlabeled observation sums, not wall time. `Some(empty)` is a
    /// successfully collected zero-activity interval; `None` is unavailable.
    /// Use `snapshot_metrics` for dimensions, lifecycle phases and turn e2e.
    pub fn runtime_metrics_summary(&self) -> Option<RuntimeMetricsSummary> {
        let snapshot = match self.snapshot_metrics() {
            Ok(snapshot) => snapshot,
            Err(_) => {
                return None;
            }
        };
        Some(RuntimeMetricsSummary::from_snapshot(&snapshot))
    }

    /// One collection interval in two views. The snapshot preserves metric
    /// names, scopes and attribute points (including lifecycle and e2e), while
    /// the compact observation sums intentionally discard those dimensions.
    /// Errors remain explicit instead of looking like a zero-activity interval.
    pub fn runtime_metrics_diagnostics(&self) -> MetricsResult<(RuntimeMetricsSummary, ResourceMetrics)> {
        let snapshot = self.snapshot_metrics()?;
        let summary = RuntimeMetricsSummary::from_snapshot(&snapshot);
        Ok((summary, snapshot))
    }

    fn metric_tags<'a>(
        &'a self,
        metrics: &MetricsClient,
        overrides: &'a [(&'a str, &'a str)],
    ) -> MetricsResult<MetricTags<'a>> {
        if !self.metrics_use_metadata_tags {
            return Ok(overrides.into());
        }
        let base = if let Some(base) = self.metrics_base.get() {
            base
        } else {
            let base = metrics.prepare_attributes(&self.metadata_tag_refs()?)?;
            self.metrics_base.get_or_init(|| base)
        };
        Ok(MetricTags {
            base: Some(base.as_ref()),
            overrides,
        })
    }

    fn tags_with_metadata<'a>(
        &'a self,
        tags: &'a [(&'a str, &'a str)],
    ) -> MetricsResult<Vec<(&'a str, &'a str)>> {
        let mut merged = self.metadata_tag_refs()?;
        merged.extend(tags.iter().copied());
        Ok(merged)
    }

    fn metadata_tag_refs(&self) -> MetricsResult<Vec<(&str, &str)>> {
        if !self.metrics_use_metadata_tags {
            return Ok(Vec::new());
        }
        SessionMetricTagValues {
            auth_mode: self.metadata.auth_mode.as_deref(),
            session_source: self.metadata.session_source.as_str(),
            originator: self.metadata.originator.as_str(),
            service_name: self.metadata.service_name.as_deref(),
            model: self.metadata.metrics_model.as_str(),
            app_version: self.metadata.app_version,
        }
        .into_tags()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        conversation_id: ThreadId,
        model: &str,
        slug: &str,
        account_id: Option<String>,
        account_email: Option<String>,
        auth_mode: Option<TelemetryAuthMode>,
        originator: String,
        log_user_prompts: bool,
        terminal_type: String,
        session_source: SessionSource,
    ) -> SessionTelemetry {
        Self {
            metadata: SessionTelemetryMetadata {
                conversation_id,
                auth_mode: auth_mode.map(|m| m.to_string()),
                auth_env: AuthEnvTelemetryMetadata::default(),
                account_id,
                account_email,
                originator: sanitize_metric_tag_value(originator.as_str()),
                service_name: None,
                session_source: session_source_metric_tag(&session_source),
                model: model.to_owned(),
                metrics_model: sanitize_metric_tag_value(model),
                slug: slug.to_owned(),
                model_reasoning_effort: None,
                log_user_prompts,
                app_version: env!("CARGO_PKG_VERSION"),
                terminal_type,
            },
            metrics: crate::metrics::global(),
            metrics_use_metadata_tags: true,
            metrics_base: OnceLock::new(),
        }
    }

    pub fn record_responses(&self, handle_responses_span: &Span, event: &ResponseEvent) {
        if handle_responses_span.is_disabled() {
            return;
        }
        handle_responses_span.record(
            "otel.name",
            SessionTelemetry::responses_type(event).as_ref(),
        );

        match event {
            ResponseEvent::OutputItemDone(item) => {
                handle_responses_span.record("from", "output_item_done");
                if let ResponseItem::FunctionCall { name, .. } = item {
                    handle_responses_span.record("tool_name", name.as_str());
                }
            }
            ResponseEvent::OutputItemAdded(item) => {
                handle_responses_span.record("from", "output_item_added");
                if let ResponseItem::FunctionCall { name, .. } = item {
                    handle_responses_span.record("tool_name", name.as_str());
                }
            }
            ResponseEvent::Completed {
                token_usage: Some(token_usage),
                ..
            } => {
                for (field, value) in completed_usage_span_fields(token_usage) {
                    // An unreported receipt component stays Empty (unknown),
                    // never a measured zero such as a 0% cache hit.
                    if let Some(value) = value {
                        handle_responses_span.record(field, value);
                    }
                }
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn conversation_starts(
        &self,
        provider_name: &str,
        reasoning_effort: Option<ReasoningEffort>,
        reasoning_summary: ReasoningSummary,
        context_window: Option<i64>,
        auto_compact_token_limit: Option<i64>,
        approval_policy: AskForApproval,
        sandbox_policy: SandboxPolicy,
        mcp_servers: Vec<&str>,
    ) {
        log_and_trace_event!(
            self,
            common: {
                event.name = "codex.conversation_starts",
                provider_name = %provider_name,
                auth.env_openai_api_key_present = self.metadata.auth_env.openai_api_key_env_present,
                auth.env_codex_api_key_present = self.metadata.auth_env.codex_api_key_env_present,
                auth.env_codex_api_key_enabled = self.metadata.auth_env.codex_api_key_env_enabled,
                auth.env_provider_key_name = self.metadata.auth_env.provider_env_key_name.as_deref(),
                auth.env_provider_key_present = self.metadata.auth_env.provider_env_key_present,
                auth.env_refresh_token_url_override_present = self.metadata.auth_env.refresh_token_url_override_present,
                reasoning_effort = reasoning_effort.as_ref().map(ToString::to_string),
                reasoning_summary = %reasoning_summary,
                context_window = context_window,
                auto_compact_token_limit = auto_compact_token_limit,
                approval_policy = %approval_policy,
                sandbox_policy = %sandbox_policy,
            },
            log: {
                mcp_servers = mcp_servers.join(", "),
            },
            trace: {
                mcp_server_count = mcp_servers.len() as i64,
            },
        );
    }

    pub async fn log_request<F, Fut>(&self, attempt: u64, f: F) -> Result<HttpResponse, HttpError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<HttpResponse, HttpError>>,
    {
        let observation = PendingObservation::new(|duration| {
            self.record_count_and_duration(
                API_CALL_COUNT_METRIC,
                API_CALL_DURATION_METRIC,
                1,
                duration,
                &[("outcome", "abandoned"), ("success", "unknown")],
            );
        });
        let response = f().await;
        let duration = observation.finish();

        let (status, error) = match &response {
            Ok(response) => (Some(response.status().as_u16()), None),
            Err(error) => (
                error.status().map(|s| s.as_u16()),
                Some(ApiRequestErrorDetail::Http(error)),
            ),
        };
        self.record_api_request_with_error(
            attempt,
            status,
            error,
            duration,
            /*auth_header_attached*/ false,
            /*auth_header_name*/ None,
            /*retry_after_unauthorized*/ false,
            /*recovery_mode*/ None,
            /*recovery_phase*/ None,
            "unknown",
            /*request_id*/ None,
            /*cf_ray*/ None,
            /*auth_error*/ None,
            /*auth_error_code*/ None,
            /*agent_identity_telemetry*/ None,
        );

        response
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_api_request(
        &self,
        attempt: u64,
        status: Option<u16>,
        error: Option<&str>,
        duration: Duration,
        auth_header_attached: bool,
        auth_header_name: Option<&str>,
        retry_after_unauthorized: bool,
        recovery_mode: Option<&str>,
        recovery_phase: Option<&str>,
        endpoint: &str,
        request_id: Option<&str>,
        cf_ray: Option<&str>,
        auth_error: Option<&str>,
        auth_error_code: Option<&str>,
        agent_identity_telemetry: Option<&AgentIdentityTelemetry>,
    ) {
        self.record_api_request_with_error(
            attempt,
            status,
            error.map(ApiRequestErrorDetail::Message),
            duration,
            auth_header_attached,
            auth_header_name,
            retry_after_unauthorized,
            recovery_mode,
            recovery_phase,
            endpoint,
            request_id,
            cf_ray,
            auth_error,
            auth_error_code,
            agent_identity_telemetry,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn record_api_request_with_error(
        &self,
        attempt: u64,
        status: Option<u16>,
        error: Option<ApiRequestErrorDetail<'_>>,
        duration: Duration,
        auth_header_attached: bool,
        auth_header_name: Option<&str>,
        retry_after_unauthorized: bool,
        recovery_mode: Option<&str>,
        recovery_phase: Option<&str>,
        endpoint: &str,
        request_id: Option<&str>,
        cf_ray: Option<&str>,
        auth_error: Option<&str>,
        auth_error_code: Option<&str>,
        agent_identity_telemetry: Option<&AgentIdentityTelemetry>,
    ) {
        if self.metrics.is_some() {
            let success = status.is_some_and(|code| (200..=299).contains(&code)) && error.is_none();
            let success_str = if success { "true" } else { "false" };
            let status_str = status.map_or(Cow::Borrowed("none"), |code| Cow::Owned(code.to_string()));
            self.record_count_and_duration(
                API_CALL_COUNT_METRIC,
                API_CALL_DURATION_METRIC,
                /*inc*/ 1,
                duration,
                &[("status", status_str.as_ref()), ("success", success_str)],
            );
        }
        log_and_trace_event!(
            self,
            common: {
                event.name = "codex.api_request",
                duration_ms = %duration.as_millis(),
                http.response.status_code = status,
                attempt = attempt,
                auth.header_attached = auth_header_attached,
                auth.header_name = auth_header_name,
                auth.retry_after_unauthorized = retry_after_unauthorized,
                auth.recovery_mode = recovery_mode,
                auth.recovery_phase = recovery_phase,
                auth.env_openai_api_key_present = self.metadata.auth_env.openai_api_key_env_present,
                auth.env_codex_api_key_present = self.metadata.auth_env.codex_api_key_env_present,
                auth.env_codex_api_key_enabled = self.metadata.auth_env.codex_api_key_env_enabled,
                auth.env_provider_key_name = self.metadata.auth_env.provider_env_key_name.as_deref(),
                auth.env_provider_key_present = self.metadata.auth_env.provider_env_key_present,
                auth.env_refresh_token_url_override_present = self.metadata.auth_env.refresh_token_url_override_present,
                auth.request_id = request_id,
                auth.cf_ray = cf_ray,
                auth.agent_id = agent_identity_telemetry.map(|metadata| metadata.agent_id.as_str()),
                auth.task_id = agent_identity_telemetry.map(|metadata| metadata.task_id.as_str()),
            },
            log: {
                // Only this enabled log callsite evaluates HTTP error Display.
                error.message = error.as_ref().map(ApiRequestErrorDetail::message).as_deref(),
                endpoint = endpoint,
                auth.error = auth_error,
                auth.error_code = auth_error_code,
            },
            trace: {
                error.present = error.is_some(),
                auth.error_present = auth_error.is_some() || auth_error_code.is_some(),
            },
        );
    }

    /// Content-free join exported under the same filters as phase records.
    /// A connection/warmup has no generating request identity.
    pub fn record_model_transport_identity(
        &self,
        logical_request_id: &str,
        sampling_request_id: Option<&str>,
        physical_attempt_id: Option<&str>,
        operation: &str,
        duration: Option<Duration>,
    ) {
        log_and_trace_event!(
            self,
            common: {
                event.name = "codex.model_transport_identity",
                logical_request_id = logical_request_id,
                sampling_request_id = sampling_request_id,
                physical_attempt_id = physical_attempt_id,
                operation = operation,
                generating = physical_attempt_id.is_some(),
                duration_ms = duration.map(|value| value.as_millis()),
            },
            log: {},
            trace: {},
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_transport_phase(
        &self,
        logical_request_id: &str,
        attempt: u64,
        phase: &str,
        duration: Option<Duration>,
        wire_bytes: Option<u64>,
        provenance: &str,
        unavailable_reason: Option<&str>,
    ) {
        self.record_transport_phase_with_response_start(
            logical_request_id, attempt, phase, duration, wire_bytes,
            provenance, unavailable_reason, None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_transport_phase_with_response_start(
        &self,
        logical_request_id: &str,
        attempt: u64,
        phase: &str,
        duration: Option<Duration>,
        wire_bytes: Option<u64>,
        provenance: &str,
        unavailable_reason: Option<&str>,
        response_start: Option<&ResponseStartTelemetry<'_>>,
    ) {
        let available = unavailable_reason.is_none();
        let available_str = if available { "true" } else { "false" };
        let tags = [("phase", phase), ("available", available_str)];
        if let Some(metrics) = &self.metrics {
            let record = || -> MetricsResult<()> {
                let attributes = metrics.attributes_for_tags(self.metric_tags(metrics, &tags)?)?;
                let tags = MetricTags {
                    base: Some(attributes.as_ref()),
                    overrides: &[],
                };
                let count_name = "codex.transport_phase.count";
                if let Some(duration) = duration {
                    metrics.record_count_and_duration_with_tags(
                        count_name, TRANSPORT_PHASE_DURATION_METRIC, 1, duration, tags,
                    )?;
                } else {
                    metrics.counter_with_tags(count_name, 1, tags)?;
                }
                if let Some(wire_bytes) = wire_bytes.and_then(|value| i64::try_from(value).ok()) {
                    metrics.histogram_with_tags("codex.transport_phase.wire_bytes", wire_bytes, tags)?;
                }
                Ok(())
            };
            if let Err(err) = record() {
                tracing::warn!("transport phase metrics failed: {err}");
            }
        }
        log_and_trace_event!(
            self,
            common: {
                event.name = "codex.transport_phase",
                clock_id = response_start.map(|_| codex_protocol::timing::process_clock_domain_id()),
                sampling_request_id = response_start.and_then(|value| value.sampling_request_id),
                physical_attempt_id = response_start.and_then(|value| value.physical_attempt_id),
                provider_request_id = response_start.and_then(|value| value.provider_request_id),
                request_send_started_ns = response_start.and_then(|value| value.request_send_started_ns),
                request_send_completed_ns = None::<u64>,
                send_completion_unavailable_reason = response_start.map(|_| "reqwest does not expose upload completion"),
                response_headers_received_ns = response_start.and_then(|value| value.response_headers_received_ns),
                provider_processing_us = response_start.and_then(|value| value.provider_processing_us),
                provider_processing_source = response_start.and_then(|value| value.provider_processing_us.map(|_| "openai-processing-ms")),
                logical_request_id = logical_request_id,
                attempt = attempt,
                phase = phase,
                duration_ms = duration.map(|value| value.as_millis()),
                duration_us = duration.map(phase_duration_us),
                wire_bytes = wire_bytes,
                provenance = provenance,
                unavailable_reason = unavailable_reason,
            },
            log: {},
            trace: {},
        );
    }

    pub fn record_sse_phase(
        &self,
        logical_request_id: &str,
        attempt: u64,
        phase: &str,
        ordinal: Option<u64>,
        duration: Duration,
    ) {
        self.record_sse_phase_with_response_start(
            logical_request_id, attempt, phase, ordinal, duration, None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_sse_phase_with_response_start(
        &self,
        logical_request_id: &str,
        attempt: u64,
        phase: &str,
        ordinal: Option<u64>,
        duration: Duration,
        response_start: Option<&ResponseStartTelemetry<'_>>,
    ) {
        let tags = [("phase", phase)];
        self.record_count_and_duration(
            "codex.sse_phase.count",
            SSE_PHASE_DURATION_METRIC,
            1,
            duration,
            &tags,
        );
        log_and_trace_event!(
            self,
            common: {
                event.name = "codex.sse_phase",
                clock_id = response_start.map(|_| codex_protocol::timing::process_clock_domain_id()),
                sampling_request_id = response_start.and_then(|value| value.sampling_request_id),
                physical_attempt_id = response_start.and_then(|value| value.physical_attempt_id),
                first_response_body_byte_ns = response_start.and_then(|value| value.first_response_body_byte_ns),
                logical_request_id = logical_request_id,
                attempt = attempt,
                phase = phase,
                ordinal = ordinal,
                duration_ms = %duration.as_millis(),
                duration_us = phase_duration_us(duration),
            },
            log: {},
            trace: {},
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_websocket_connect(
        &self,
        duration: Duration,
        status: Option<u16>,
        error: Option<&str>,
        auth_header_attached: bool,
        auth_header_name: Option<&str>,
        retry_after_unauthorized: bool,
        recovery_mode: Option<&str>,
        recovery_phase: Option<&str>,
        endpoint: &str,
        connection_reused: bool,
        request_id: Option<&str>,
        cf_ray: Option<&str>,
        auth_error: Option<&str>,
        auth_error_code: Option<&str>,
        agent_identity_telemetry: Option<&AgentIdentityTelemetry>,
    ) {
        let success = error.is_none()
            && status
                .map(|code| code == 101 || (200..=299).contains(&code))
                .unwrap_or(true);
        let success_str = if success { "true" } else { "false" };
        log_and_trace_event!(
            self,
            common: {
                event.name = "codex.websocket_connect",
                duration_ms = %duration.as_millis(),
                http.response.status_code = status,
                success = success_str,
                auth.header_attached = auth_header_attached,
                auth.header_name = auth_header_name,
                auth.retry_after_unauthorized = retry_after_unauthorized,
                auth.recovery_mode = recovery_mode,
                auth.recovery_phase = recovery_phase,
                auth.env_openai_api_key_present = self.metadata.auth_env.openai_api_key_env_present,
                auth.env_codex_api_key_present = self.metadata.auth_env.codex_api_key_env_present,
                auth.env_codex_api_key_enabled = self.metadata.auth_env.codex_api_key_env_enabled,
                auth.env_provider_key_name = self.metadata.auth_env.provider_env_key_name.as_deref(),
                auth.env_provider_key_present = self.metadata.auth_env.provider_env_key_present,
                auth.env_refresh_token_url_override_present = self.metadata.auth_env.refresh_token_url_override_present,
                auth.connection_reused = connection_reused,
                auth.request_id = request_id,
                auth.cf_ray = cf_ray,
                auth.agent_id = agent_identity_telemetry.map(|metadata| metadata.agent_id.as_str()),
                auth.task_id = agent_identity_telemetry.map(|metadata| metadata.task_id.as_str()),
            },
            log: {
                error.message = error,
                endpoint = endpoint,
                auth.error = auth_error,
                auth.error_code = auth_error_code,
            },
            trace: {
                error.present = error.is_some(),
                auth.error_present = auth_error.is_some() || auth_error_code.is_some(),
            },
        );
    }

    pub fn record_websocket_request(
        &self,
        duration: Duration,
        error: Option<&str>,
        connection_reused: bool,
        agent_identity_telemetry: Option<&AgentIdentityTelemetry>,
    ) {
        let success_str = if error.is_none() { "true" } else { "false" };
        self.record_count_and_duration(
            WEBSOCKET_REQUEST_COUNT_METRIC,
            WEBSOCKET_REQUEST_DURATION_METRIC,
            /*inc*/ 1,
            duration,
            &[("success", success_str)],
        );
        log_and_trace_event!(
            self,
            common: {
                event.name = "codex.websocket_request",
                duration_ms = %duration.as_millis(),
                success = success_str,
                auth.env_openai_api_key_present = self.metadata.auth_env.openai_api_key_env_present,
                auth.env_codex_api_key_present = self.metadata.auth_env.codex_api_key_env_present,
                auth.env_codex_api_key_enabled = self.metadata.auth_env.codex_api_key_env_enabled,
                auth.env_provider_key_name = self.metadata.auth_env.provider_env_key_name.as_deref(),
                auth.env_provider_key_present = self.metadata.auth_env.provider_env_key_present,
                auth.env_refresh_token_url_override_present = self.metadata.auth_env.refresh_token_url_override_present,
                auth.connection_reused = connection_reused,
                auth.agent_id = agent_identity_telemetry.map(|metadata| metadata.agent_id.as_str()),
                auth.task_id = agent_identity_telemetry.map(|metadata| metadata.task_id.as_str()),
            },
            log: {
                error.message = error,
            },
            trace: {
                error.present = error.is_some(),
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_auth_recovery(
        &self,
        mode: &str,
        step: &str,
        outcome: &str,
        request_id: Option<&str>,
        cf_ray: Option<&str>,
        auth_error: Option<&str>,
        auth_error_code: Option<&str>,
        recovery_reason: Option<&str>,
        auth_state_changed: Option<bool>,
    ) {
        log_and_trace_event!(
            self,
            common: {
                event.name = "codex.auth_recovery",
                auth.mode = mode,
                auth.step = step,
                auth.outcome = outcome,
                auth.request_id = request_id,
                auth.cf_ray = cf_ray,
                auth.recovery_reason = recovery_reason,
                auth.state_changed = auth_state_changed,
            },
            log: {
                auth.error = auth_error,
                auth.error_code = auth_error_code,
            },
            trace: {
                auth.error_present = auth_error.is_some() || auth_error_code.is_some(),
            },
        );
    }


    /// Connection-correlated provider observations do not establish the
    /// generating attempt of a timing frame without provider identity.
    /// The Responses request observes only up to completion; idle cleanup and
    /// the handshake probe are not response polls.
    pub fn record_websocket_event_with_transport(
        &self,
        result: &Result<
            Option<
                Result<
                    tokio_tungstenite::tungstenite::Message,
                    tokio_tungstenite::tungstenite::Error,
                >,
            >,
            ApiError,
        >,
        duration: Duration,
        logical_request_id: Option<&str>,
    ) {
        if self.metrics.is_none()
            && !tracing::enabled!(target: crate::targets::OTEL_LOG_ONLY_TARGET, tracing::Level::INFO)
            && !tracing::enabled!(target: crate::targets::OTEL_TRACE_SAFE_TARGET, tracing::Level::INFO)
        {
            return;
        }
        let record = |tags: &[(&str, &str)]| {
            self.record_count_and_duration(
                WEBSOCKET_EVENT_COUNT_METRIC,
                WEBSOCKET_EVENT_DURATION_METRIC,
                /*inc*/ 1,
                duration,
                tags,
            );
        };
        let record_termination = |termination| {
            record(&[
                ("kind", WEBSOCKET_UNKNOWN_KIND),
                ("success", "false"),
                ("premature_termination", termination),
            ]);
        };
        let mut kind = WEBSOCKET_UNKNOWN_KIND;
        let mut success = true;

        match result {
            Ok(Some(Ok(message))) => match message {
                tokio_tungstenite::tungstenite::Message::Text(text) => {
                    match super::websocket_telemetry::parse(text) {
                        Ok(frame) => {
                            kind = frame.kind.tag();
                            success = frame.kind.succeeded();
                            if matches!(frame.kind, EventKind::ServerTiming) {
                                self.record_responses_websocket_timing_receipt(
                                    frame.timing.as_ref(),
                                    logical_request_id,
                                );
                                self.record_responses_websocket_timing_metrics(frame.timing.as_ref());
                            }
                        }
                        Err(_) => {
                            kind = "parse_error";
                            success = false;
                        }
                    }
                }
                tokio_tungstenite::tungstenite::Message::Ping(_)
                | tokio_tungstenite::tungstenite::Message::Pong(_) => {
                    return;
                }
                tokio_tungstenite::tungstenite::Message::Close(frame) => {
                    // A normal wire close still terminates an unfinished response.
                    // Keep the failure sample without recording raw reasons or codes.
                    let termination = match frame.as_ref().map(|frame| u16::from(frame.code)) {
                        Some(1000) => "normal_close",
                        Some(1001) => "going_away",
                        Some(_) => "other_close",
                        None => "close_without_code",
                    };
                    record_termination(termination);
                    return;
                }
                tokio_tungstenite::tungstenite::Message::Binary(_)
                | tokio_tungstenite::tungstenite::Message::Frame(_) => {
                    success = false;
                }
            },
            Ok(None) => {
                record_termination("eof");
                return;
            }
            Ok(Some(Err(_))) | Err(_) => {
                success = false;
            }
        }

        let success_str = if success { "true" } else { "false" };
        record(&[("kind", kind), ("success", success_str)]);
    }

    pub fn log_sse_event<E>(
        &self,
        response: &Result<Option<Result<StreamEvent, StreamError<E>>>, Elapsed>,
        duration: Duration,
    ) where
        E: std::fmt::Display,
    {
        match response {
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(error))) => {
                self.sse_event_failed(/*kind*/ None, duration, error);
            }
            Ok(None) => {}
            Err(_) => {
                self.sse_event_failed(
                    /*kind*/ None,
                    duration,
                    &"idle timeout waiting for SSE",
                );
            }
        }
    }

    pub fn log_sse_event_result(
        &self,
        kind: &str,
        duration: Duration,
        error: Option<&dyn std::fmt::Display>,
    ) {
        match error {
            Some(error) => self.sse_event_failed(Some(kind), duration, error),
            None => self.sse_event(kind, duration),
        }
    }

    fn sse_event(&self, kind: &str, duration: Duration) {
        self.record_count_and_duration(
            SSE_EVENT_COUNT_METRIC,
            SSE_EVENT_DURATION_METRIC,
            /*inc*/ 1,
            duration,
            &[("kind", kind), ("success", "true")],
        );
        log_event!(
            self,
            event.name = "codex.sse_event",
            event.kind = %kind,
            duration_ms = %duration.as_millis(),
        );
    }

    pub fn sse_event_failed<T>(&self, kind: Option<&str>, duration: Duration, error: &T)
    where
        T: std::fmt::Display + ?Sized,
    {
        let kind_str = kind.unwrap_or(SSE_UNKNOWN_KIND);
        self.record_count_and_duration(
            SSE_EVENT_COUNT_METRIC,
            SSE_EVENT_DURATION_METRIC,
            /*inc*/ 1,
            duration,
            &[("kind", kind_str), ("success", "false")],
        );
        match kind {
            Some(kind) => log_event!(
                self,
                event.name = "codex.sse_event",
                event.kind = %kind,
                duration_ms = %duration.as_millis(),
                error.message = %error,
            ),
            None => log_event!(
                self,
                event.name = "codex.sse_event",
                duration_ms = %duration.as_millis(),
                error.message = %error,
            ),
        }
        trace_event!(
            self,
            event.name = "codex.sse_event",
            event.kind = %kind_str,
            duration_ms = %duration.as_millis(),
            error.present = true,
        );
    }

    pub fn see_event_completed_failed<T>(&self, error: &T)
    where
        T: std::fmt::Display,
    {
        log_and_trace_event!(
            self,
            common: {
                event.name = "codex.sse_event",
                event.kind = %"response.completed",
            },
            log: {
                error.message = %error,
            },
            trace: {
                error.present = true,
            },
        );
    }

    pub fn sse_event_completed(
        &self,
        input_token_count: i64,
        output_token_count: i64,
        cached_token_count: Option<i64>,
        reasoning_token_count: Option<i64>,
        tool_token_count: i64,
        ttft_ms: Option<i64>,
    ) {
        log_and_trace_event!(
            self,
            common: {
                event.name = "codex.sse_event",
                event.kind = %"response.completed",
                input_token_count = %input_token_count,
                output_token_count = %output_token_count,
                cached_token_count = cached_token_count,
                reasoning_token_count = reasoning_token_count,
                tool_token_count = %tool_token_count,
                ttft_ms = ttft_ms,
                ttft_semantics = "decoded_content_v2",
                model_reasoning_effort = self.metadata.model_reasoning_effort.as_deref(),
            },
            log: {},
            trace: {},
        );
    }

    /// Emits only the explicit allowlist in [`ModelAttemptTelemetry`].
    pub fn model_attempt_logging_enabled(&self) -> bool {
        tracing::enabled!(
            target: crate::targets::OTEL_LOG_ONLY_TARGET,
            tracing::Level::INFO
        )
    }

    /// Content-free attempt receipts are also available to trace-only captures.
    pub fn model_attempt_telemetry_enabled(&self) -> bool {
        self.model_attempt_logging_enabled()
            || tracing::enabled!(
                target: crate::targets::OTEL_TRACE_SAFE_TARGET,
                tracing::Level::INFO
            )
    }

    /// Emits only the explicit allowlist in [`ModelAttemptTelemetry`].
    pub fn model_attempt_completed(&self, record: &ModelAttemptTelemetry) {
        let model = normalized_model_attempt_model(&self.metadata.model);
        trace_event!(self, labels: (model, normalized_model_attempt_label(&self.metadata.slug)),
            event.name = if record.details_only { "codex.model_attempt_details" } else { "codex.model_attempt" },
            schema_version = 2_u32,
            clock_id = %record.clock_id,
            attempt_started_us = record.attempt_started_us,
            // Origin and relative offsets are each truncated to microseconds.
            clock_uncertainty_us = 2_u64,
            dispatch_boundary = "client_transport_submission",
            turn_id = record.turn_id.as_deref(),
            generation_index = record.generation_index,
            sampling_request_id = %record.sampling_request_id,
            attempt_id = %record.attempt_id,
            retry_index = record.retry_index,
            retry_reason = record.retry_reason.as_str(),
            outcome = record.outcome.as_str(),
            request_kind = record.request_kind.as_str(),
            transport = record.transport.as_str(),
            diagnostics_available = record.diagnostics_available,
            connection_reused = record.connection_reused,
            baseline_generation = record.baseline_generation,
            provider_baseline = record.provider_baseline.as_str(),
            previous_response_id_present = record.previous_response_id_present,
            local_projection_policy_active = record.local_projection_policy_active,
            fresh_response_id_established = record.fresh_response_id_established,
            // Provider-supplied ID strings and detailed component attribution remain log-only.
            response_id_present = record.response_id.is_some(),
            wire_request_bytes = record.diagnostics_available.then_some(record.wire_request_bytes),
            logical_request_bytes = record.diagnostics_available.then_some(record.logical_request_bytes),
            input_token_count = record.input_tokens,
            cached_input_token_count = record.cached_input_tokens,
            output_token_count = record.output_tokens,
            reasoning_output_token_count = record.reasoning_output_tokens,
            total_token_count = record.total_tokens,
            request_construction_us = record.request_construction_us,
            queue_us = record.queue_us,
            connection_setup_us = record.connection_setup_us,
            transport_us = record.transport_us,
            dispatch_ready_us = record.dispatch_ready_us,
            stream_established_us = record.stream_established_us,
            first_provider_event_us = record.first_provider_event_us,
            first_model_output_us = record.first_model_output_us,
            first_actionable_output_us = record.first_actionable_output_us,
            first_visible_output_us = record.first_visible_output_us,
            completed_us = record.completed_us,
        );
        if !self.model_attempt_logging_enabled() {
            return;
        }
        let prompt_context_categories = super::model_attempt_detail::serialize(
            record,
            "prompt_context_categories",
            &record.prompt_context_categories,
        );
        let tool_schema_breakdown = super::model_attempt_detail::serialize(
            record,
            "tool_schema_breakdown",
            &record.tool_schema_breakdown,
        );
        let tool_result_attribution = super::model_attempt_detail::serialize(
            record,
            "tool_result_attribution",
            &record.tool_result_attribution,
        );
        let prompt_category_estimated_tokens = record
            .prompt_context_categories
            .iter()
            .fold(0_u64, |total, category| {
                total.saturating_add(category.approx_tokens)
            });
        let local_prompt_reconciliation_residual = signed_u64_difference(
            record.full_prompt_estimated_tokens,
            prompt_category_estimated_tokens,
        );
        let provider_prompt_reconciliation_residual = record.input_tokens.map(|input_tokens| {
            signed_i64_u64_difference(input_tokens, prompt_category_estimated_tokens)
        });
        let provider = self
            .metadata
            .service_name
            .as_deref()
            .and_then(normalized_model_attempt_label);
        tracing::event!(
                target: crate::targets::OTEL_LOG_ONLY_TARGET,
                tracing::Level::INFO,
                event.name = if record.details_only { "codex.model_attempt_details" } else { "codex.model_attempt" },
                schema_version = 2_u32,
                diagnostics_available = record.diagnostics_available,
                clock_id = %record.clock_id,
                attempt_started_us = record.attempt_started_us,
                clock_uncertainty_us = 2_u64,
                dispatch_boundary = "client_transport_submission",
                turn_id = record.turn_id.as_deref(),
                generation_index = record.generation_index,
                generation_purpose = record.generation_purpose.as_deref(),
                generation_disposition = record.generation_disposition.as_deref(),
                relevant_state_fingerprint = record.relevant_state_fingerprint.as_deref(),
                sampling_request_id = %record.sampling_request_id,
                attempt_id = %record.attempt_id,
                retry_index = record.retry_index,
                retry_reason = record.retry_reason.as_str(),
                outcome = record.outcome.as_str(),
                request_kind = record.request_kind.as_str(),
                transport = record.transport.as_str(),
                connection_reused = record.connection_reused,
                baseline_generation = record.baseline_generation,
                provider_baseline = record.provider_baseline.as_str(),
                previous_response_id_present = record.previous_response_id_present,
                local_projection_policy_active = record.local_projection_policy_active,
                fresh_response_id_established = record.fresh_response_id_established,
                provider = provider,
                model = model,
                input_token_count = record.input_tokens,
                cached_input_token_count = record.cached_input_tokens,
                uncached_input_token_count = record.uncached_input_tokens,
                response_id = record.response_id.as_deref(),
                output_token_count = record.output_tokens,
                reasoning_output_token_count = record.reasoning_output_tokens,
                total_token_count = record.total_tokens,
                tool_token_count = record.tool_token_count,
                wire_request_bytes = record.wire_request_bytes,
                logical_request_bytes = record.logical_request_bytes,
                base_instructions_bytes = record.base_instructions_bytes,
                tool_schemas_bytes = record.tool_schemas_bytes,
                conversation_history_bytes = record.conversation_history_bytes,
                current_input_bytes = record.current_input_bytes,
                repository_context_bytes = record.repository_context_bytes,
                skills_bytes = record.skills_bytes,
                other_injected_context_bytes = record.other_injected_context_bytes,
                envelope_overhead_bytes = record.envelope_overhead_bytes,
                reconciliation_residual_bytes = record.reconciliation_residual_bytes,
                prompt_token_accounting_basis = "full_logical_prompt",
                prompt_estimate_basis = "byte_div_4_image_budget_v1",
                tool_result_tokenizer_basis = "o200k_base_serialized_item_v1",
                tool_result_billing_basis = "unavailable",
                usage_basis = "provider_reported_request_totals",
                cached_input_basis = "provider_reported_request_subset_not_additive",
                tool_result_attribution = tool_result_attribution.inline.as_deref(),
                tool_result_attribution_chunks = tool_result_attribution.chunks,
                tool_result_attribution_items = tool_result_attribution.items,
                prompt_context_categories = prompt_context_categories.inline.as_deref(),
                prompt_context_categories_chunks = prompt_context_categories.chunks,
                prompt_context_categories_items = prompt_context_categories.items,
                prompt_category_estimated_tokens = prompt_category_estimated_tokens,
                relevance_proxy_basis = "producer_selected_context_plus_observed_tool_calls",
                producer_selected_context_tokens = record.producer_selected_context_tokens,
                producer_selected_context_density_bps = record.producer_selected_context_density_bps,
                observed_selected_tool_schema_tokens = record.observed_selected_tool_schema_tokens,
                operational_relevance_proxy_tokens = record.operational_relevance_proxy_tokens,
                operational_relevance_proxy_density_bps = record.operational_relevance_proxy_density_bps,
                tool_schema_breakdown = tool_schema_breakdown.inline.as_deref(),
                tool_schema_breakdown_chunks = tool_schema_breakdown.chunks,
                tool_schema_breakdown_items = tool_schema_breakdown.items,
                full_prompt_estimated_tokens = record.full_prompt_estimated_tokens,
                local_prompt_reconciliation_residual = local_prompt_reconciliation_residual,
                provider_prompt_reconciliation_residual = provider_prompt_reconciliation_residual,
                fixed_prefix_reuse_eligible = record.fixed_prefix_reuse_eligible,
                logical_context_tokens = record.logical_context_tokens,
                active_component_bytes = record.active_component_bytes,
                local_constructed_bytes = record.local_constructed_bytes,
                local_reused_bytes = record.local_reused_bytes,
                local_component_reuse_count = record.local_component_reuse_count,
                request_construction_us = record.request_construction_us,
                queue_us = record.queue_us,
                connection_setup_us = record.connection_setup_us,
                transport_us = record.transport_us,
                dispatch_ready_us = record.dispatch_ready_us,
                stream_established_us = record.stream_established_us,
                first_provider_event_us = record.first_provider_event_us,
                first_model_output_us = record.first_model_output_us,
                first_actionable_output_us = record.first_actionable_output_us,
                first_visible_output_us = record.first_visible_output_us,
                stream_delivery_json = record.stream_delivery_json.as_deref(),
                completed_us = record.completed_us,
        );
    }

    /// Emits bounded component metadata. Text and filesystem provenance are
    /// intentionally absent; identities are opaque, versioned digests.
    pub fn model_context_component(&self, record: &ModelContextComponentTelemetry) {
        let kind = normalized_model_attempt_label(&record.kind);
        let semantic_id = normalized_context_component_semantic_id(&record.semantic_id);
        let content_hash = normalized_context_component_hash(&record.content_hash);
        let disposition = normalized_model_attempt_label(&record.disposition);
        tracing::event!(
            target: crate::targets::OTEL_LOG_ONLY_TARGET,
            tracing::Level::INFO,
            event.name = "codex.model_context_component",
            sampling_request_id = %record.sampling_request_id,
            attempt_id = %record.attempt_id,
            retry_index = record.retry_index,
            component_kind = kind,
            contract_version = record.contract_version,
            semantic_id = semantic_id,
            content_hash = content_hash,
            serialized_bytes = record.serialized_bytes,
            approx_tokens = record.approx_tokens,
            active = record.active,
            disposition = disposition,
            local_reused = record.local_reused,
            baseline_generation = record.baseline_generation,
            provider_baseline = record.provider_baseline.as_str(),
            previous_response_id_present = record.previous_response_id_present,
            local_projection_policy_active = record.local_projection_policy_active,
            fresh_response_id_established = record.fresh_response_id_established,
        );
    }

    pub fn user_prompt(&self, items: &[UserInput]) {
        let log_enabled = self.model_attempt_logging_enabled();
        if !log_enabled
            && !tracing::enabled!(
                target: crate::targets::OTEL_TRACE_SAFE_TARGET,
                tracing::Level::INFO
            )
        {
            return;
        }
        let summary = summarize_user_prompt(items, self.metadata.log_user_prompts && log_enabled);
        let prompt_to_log = summary.prompt.as_deref().unwrap_or("[REDACTED]");

        log_event!(
            self,
            event.name = "codex.user_prompt",
            prompt_length = %summary.prompt_length,
            prompt = %prompt_to_log,
        );
        trace_event!(
            self,
            event.name = "codex.user_prompt",
            prompt_length = %summary.prompt_length,
            text_input_count = summary.text_input_count as i64,
            image_input_count = summary.image_input_count as i64,
            local_image_input_count = summary.local_image_input_count as i64,
        );
    }

    pub fn tool_decision(
        &self,
        tool_name: &str,
        call_id: &str,
        decision: &ReviewDecision,
        source: ToolDecisionSource,
    ) {
        log_event!(
            self,
            event.name = "codex.tool_decision",
            tool_name = %tool_name,
            call_id = %call_id,
            decision = %decision.clone().to_string().to_lowercase(),
            source = %source.to_string(),
        );
    }

    pub fn sandbox_outcome(
        &self,
        tool_name: &str,
        call_id: &str,
        outcome: &str,
        initial_duration: Duration,
        escalated_duration: Option<Duration>,
    ) {
        let initial_duration_ms = initial_duration.as_millis().min(i64::MAX as u128) as i64;
        let escalated_duration_ms =
            escalated_duration.map(|duration| duration.as_millis().min(i64::MAX as u128) as i64);
        log_event!(
            self,
            event.name = "codex.sandbox_outcome",
            tool_name = %tool_name,
            call_id = %call_id,
            outcome = %outcome,
            initial_duration_ms = initial_duration_ms,
            escalated_duration_ms = escalated_duration_ms,
        );
        trace_event!(
            self,
            event.name = "codex.sandbox_outcome",
            tool_name = %tool_name,
            call_id = %call_id,
            outcome = %outcome,
            initial_duration_ms = initial_duration_ms,
            escalated_duration_ms = escalated_duration_ms,
        );
    }

    /// Records a result, or an abandonment when the pending call is dropped.
    ///
    /// On completion, the recorder sets `tool` and `success`; `outcome` is
    /// a caller-owned extra tag and is not the recorder's cancellation state.
    /// On abandonment, the recorder replaces all three tags with its own.
    #[allow(clippy::too_many_arguments)]
    pub async fn log_tool_result_with_tags<F, Fut, T, E, IsSuccess, Describe, Output>(
        &self,
        tool_name: &str,
        call_id: &str,
        arguments: &str,
        extra_tags: &[(&str, &str)],
        extra_trace_fields: &[(&str, &str)],
        f: F,
        is_success: IsSuccess,
        describe: Describe,
    ) -> Result<T, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, E>>,
        IsSuccess: FnOnce(&T) -> bool,
        Describe: FnOnce(&T) -> Output,
        Output: Into<ToolResultOutputStats>,
        E: std::fmt::Display,
    {
        let observation = PendingObservation::new(|duration| {
            if self.metrics.is_some() {
                let mut tags = Vec::with_capacity(3 + extra_tags.len());
                tags.extend(extra_tags.iter().copied().filter(|(key, _)| {
                    !matches!(*key, "tool" | "outcome" | "success")
                }));
                tags.extend([
                    ("tool", tool_name),
                    ("outcome", "abandoned"),
                    ("success", "unknown"),
                ]);
                self.record_count_and_duration(
                    TOOL_CALL_COUNT_METRIC,
                    TOOL_CALL_DURATION_METRIC,
                    1,
                    duration,
                    &tags,
                );
            }
            // An attempted tool whose future was dropped has no result payload.
            // Give that metric observation its own matching terminal event
            // rather than manufacturing an ordinary successful/failed result.
            trace_event!(self,
                event.name = "codex.tool_abandoned",
                tool_name = %tool_name,
                call_id = %call_id,
                outcome = "abandoned",
                duration_ms = %duration.as_millis(),
                result_available = false,
            );
        });
        let result = f().await;
        let duration = observation.finish();

        let success = match &result {
            Ok(value) => is_success(value),
            Err(_) => false,
        };
        self.record_tool_result_metrics(tool_name, duration, success, extra_tags);
        if tool_result_events_enabled() {
            let output: ToolResultOutputStats = match &result {
                Ok(value) => describe(value).into(),
                Err(error) => ToolResultOutputStats::from_display(error),
            };
            self.emit_tool_result_with_stats(
                tool_name,
                call_id,
                arguments,
                duration,
                success,
                output,
                extra_trace_fields,
            );
        }

        result
    }

    pub fn log_tool_failed(&self, tool_name: &str, error: &str) {
        if !tool_result_events_enabled() {
            return;
        }
        let output_line_count = error.lines().count() as i64;
        log_event!(
            self,
            event.name = "codex.tool_result",
            tool_name = %tool_name,
            duration_ms = %Duration::ZERO.as_millis(),
            success = %false,
            output_length = error.len() as i64,
            output_utf8_bytes = error.len() as i64,
            length_unit = "utf8_bytes",
            output_line_count = output_line_count,
            mcp_server = "",
            mcp_server_origin = "",
        );
        trace_event!(
            self,
            event.name = "codex.tool_result",
            tool_name = %tool_name,
            duration_ms = %Duration::ZERO.as_millis(),
            success = %false,
            output_length = error.len() as i64,
            output_utf8_bytes = error.len() as i64,
            length_unit = "utf8_bytes",
            output_line_count = output_line_count,
            tool_origin = %"builtin",
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn tool_result_with_tags(
        &self,
        tool_name: &str,
        call_id: &str,
        arguments: &str,
        duration: Duration,
        success: bool,
        output: &str,
        extra_tags: &[(&str, &str)],
        extra_trace_fields: &[(&str, &str)],
    ) {
        self.record_tool_result_metrics(tool_name, duration, success, extra_tags);
        if !tool_result_events_enabled() {
            return;
        }
        self.emit_tool_result_with_stats(
            tool_name, call_id, arguments, duration, success, output.into(), extra_trace_fields,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_tool_result_with_stats(
        &self,
        tool_name: &str,
        call_id: &str,
        arguments: &str,
        duration: Duration,
        success: bool,
        output: ToolResultOutputStats,
        extra_trace_fields: &[(&str, &str)],
    ) {
        let output_line_count = output.line_count as i64;
        let success_str = if success { "true" } else { "false" };
        let mcp_server = trace_field_value(extra_trace_fields, "mcp_server").unwrap_or("");
        let mcp_server_origin =
            trace_field_value(extra_trace_fields, "mcp_server_origin").unwrap_or("");
        log_event!(
            self,
            event.name = "codex.tool_result",
            tool_name = %tool_name,
            call_id = %call_id,
            duration_ms = %duration.as_millis(),
            success = %success_str,
            arguments_length = arguments.len() as i64,
            output_length = output.utf8_bytes as i64,
            output_utf8_bytes = output.utf8_bytes as i64,
            length_unit = "utf8_bytes",
            output_line_count = output_line_count,
            mcp_server = %mcp_server,
            mcp_server_origin = %mcp_server_origin,
        );
        trace_event!(
            self,
            event.name = "codex.tool_result",
            tool_name = %tool_name,
            call_id = %call_id,
            duration_ms = %duration.as_millis(),
            success = %success_str,
            arguments_length = arguments.len() as i64,
            output_length = output.utf8_bytes as i64,
            output_utf8_bytes = output.utf8_bytes as i64,
            length_unit = "utf8_bytes",
            output_line_count = output_line_count,
            tool_origin = if mcp_server.is_empty() { "builtin" } else { "mcp" },
            mcp_tool = !mcp_server.is_empty(),
        );
    }

    fn record_tool_result_metrics(
        &self,
        tool_name: &str,
        duration: Duration,
        success: bool,
        extra_tags: &[(&str, &str)],
    ) {
        if self.metrics.is_none() {
            return;
        }
        let success_str = if success { "true" } else { "false" };
        let mut tags = Vec::with_capacity(2 + extra_tags.len());
        tags.extend(
            extra_tags
                .iter()
                .copied()
                .filter(|(key, _)| !matches!(*key, "tool" | "success")),
        );
        tags.extend([("tool", tool_name), ("success", success_str)]);
        self.record_count_and_duration(
            TOOL_CALL_COUNT_METRIC,
            TOOL_CALL_DURATION_METRIC,
            /*inc*/ 1,
            duration,
            &tags,
        );
    }

    fn record_responses_websocket_timing_receipt(
        &self,
        timing: Option<&serde_json::Map<String, serde_json::Value>>,
        logical_request_id: Option<&str>,
    ) {
        let field = |name: &str| {
            let raw = timing.and_then(|value| value.get(name));
            duration_from_ms_value(raw)?;
            raw?.as_f64()
        };
        // Preserve provider definitions and fractional milliseconds. IDs are
        // structured receipt fields, never high-cardinality histogram tags.
        log_and_trace_event!(self,
            common: {
                event.name = "codex.provider_websocket_timing",
                logical_request_id = logical_request_id,
                attempt_correlation = "unknown_provider_frame_has_no_attempt_identity",
                provenance = "provider_reported",
                responses_duration_excl_engine_and_client_tool_time_ms = field(RESPONSES_API_OVERHEAD_FIELD),
                engine_service_total_ms = field(RESPONSES_API_INFERENCE_FIELD),
                engine_iapi_ttft_total_ms = field(RESPONSES_API_ENGINE_IAPI_TTFT_FIELD),
                engine_service_ttft_total_ms = field(RESPONSES_API_ENGINE_SERVICE_TTFT_FIELD),
                engine_iapi_tbt_across_engine_calls_ms = field(RESPONSES_API_ENGINE_IAPI_TBT_FIELD),
                engine_service_tbt_across_engine_calls_ms = field(RESPONSES_API_ENGINE_SERVICE_TBT_FIELD),
            },
            log: {}, trace: {},
        );
    }

    fn record_responses_websocket_timing_metrics(
        &self,
        timing_metrics: Option<&serde_json::Map<String, serde_json::Value>>,
    ) {
        for &(field, metric) in &RESPONSES_API_TIMING_METRICS {
            let value = timing_metrics.and_then(|timing| timing.get(field));
            if let Some(duration) = duration_from_ms_value(value) {
                self.record_duration(metric, duration, &[]);
            }
        }
    }

    fn responses_type(event: &ResponseEvent) -> Cow<'static, str> {
        match event {
            ResponseEvent::Created => "created".into(),
            ResponseEvent::OutputItemDone(item) | ResponseEvent::OutputItemAdded(item) => {
                SessionTelemetry::responses_item_type(item)
            }
            ResponseEvent::Completed { .. } => "completed".into(),
            ResponseEvent::OutputTextDelta(_) => "text_delta".into(),
            ResponseEvent::ToolCallInputDelta { .. } => "tool_input_delta".into(),
            ResponseEvent::ReasoningSummaryDelta { .. } => "reasoning_summary_delta".into(),
            ResponseEvent::ReasoningSummaryDone { .. } => "reasoning_summary_done".into(),
            ResponseEvent::ReasoningContentDelta { .. } => "reasoning_content_delta".into(),
            ResponseEvent::ReasoningSummaryPartAdded { .. } => {
                "reasoning_summary_part_added".into()
            }
            ResponseEvent::ServerModel(_) => "server_model".into(),
            ResponseEvent::ModelVerifications(_) => "model_verifications".into(),
            ResponseEvent::TurnModerationMetadata(_) => "turn_moderation_metadata".into(),
            ResponseEvent::SafetyBuffering(_) => "safety_buffering".into(),
            ResponseEvent::ServerReasoningIncluded(_) => "server_reasoning_included".into(),
            ResponseEvent::RateLimits(_) => "rate_limits".into(),
            ResponseEvent::ModelsEtag(_) => "models_etag".into(),
        }
    }

    fn responses_item_type(item: &ResponseItem) -> Cow<'static, str> {
        match item {
            ResponseItem::AdditionalTools { .. } => "additional_tools".into(),
            ResponseItem::Message { role, .. } => format!("message_from_{role}").into(),
            ResponseItem::AgentMessage { .. } => "agent_message".into(),
            ResponseItem::Reasoning { .. } => "reasoning".into(),
            ResponseItem::LocalShellCall { .. } => "local_shell_call".into(),
            ResponseItem::FunctionCall { .. } => "function_call".into(),
            ResponseItem::ToolSearchCall { .. } => "tool_search_call".into(),
            ResponseItem::FunctionCallOutput { .. } => "function_call_output".into(),
            ResponseItem::ToolSearchOutput { .. } => "tool_search_output".into(),
            ResponseItem::CustomToolCall { .. } => "custom_tool_call".into(),
            ResponseItem::CustomToolCallOutput { .. } => "custom_tool_call_output".into(),
            ResponseItem::WebSearchCall { .. } => "web_search_call".into(),
            ResponseItem::ImageGenerationCall { .. } => "image_generation_call".into(),
            ResponseItem::Compaction { .. } => "compaction".into(),
            ResponseItem::ConfigurationUpdate { .. } => "configuration_update".into(),
            ResponseItem::CompactionTrigger { .. } => "compaction_trigger".into(),
            ResponseItem::ContextCompaction { .. } => "context_compaction".into(),
            ResponseItem::Other => "other".into(),
        }
    }
}

fn duration_from_ms_value(value: Option<&serde_json::Value>) -> Option<Duration> {
    let value = value?;
    let ms = value
        .as_f64()
        .or_else(|| value.as_i64().map(|v| v as f64))
        .or_else(|| value.as_u64().map(|v| v as f64))?;
    if !ms.is_finite() || ms < 0.0 {
        return None;
    }
    // Keep fractional milliseconds; the runtime summary rounds only after summing a window.
    let clamped = ms.min(u64::MAX as f64);
    Some(Duration::from_secs_f64(clamped / 1000.0))
}

/// `handle_responses` span attributes for a completed response. Only receipt
/// components the provider reported are known; `None` leaves the span field
/// unrecorded, matching the attempt event and turn metrics.
fn completed_usage_span_fields(
    token_usage: &codex_protocol::protocol::TokenUsage,
) -> [(&'static str, Option<i64>); 5] {
    [
        ("gen_ai.usage.input_tokens", token_usage.known_input()),
        (
            "gen_ai.usage.cache_read.input_tokens",
            token_usage.known_cached_input(),
        ),
        ("gen_ai.usage.output_tokens", token_usage.known_output()),
        (
            "codex.usage.reasoning_output_tokens",
            token_usage.known_reasoning_output(),
        ),
        ("codex.usage.total_tokens", token_usage.known_total()),
    ]
}





