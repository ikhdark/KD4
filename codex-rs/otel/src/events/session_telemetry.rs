//! Session telemetry identity: metadata, builders, construction and the session-start event.

mod metric_recording;
mod pending_observation;
mod plugin_install;
mod tools;
mod transport;
mod user_prompt;

use crate::events::emission::log_and_trace_event;
use crate::events::emission::log_event;
use crate::events::emission::trace_event;
use crate::metrics::MetricsClient;
use crate::metrics::STARTUP_PHASE_DURATION_METRIC;
use crate::metrics::TURN_TTFT_DURATION_METRIC;
use crate::sanitize_metric_tag_value;
use codex_protocol::auth::AuthMode;
use codex_protocol::ThreadId;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::SandboxPolicy;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use opentelemetry::KeyValue;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use pending_observation::ABANDONED_OUTCOME;
use pending_observation::ABANDONED_TAGS;
use pending_observation::PendingObservation;
use plugin_install::bool_tag;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

/// Output dimensions recorded by tool-result events; the body is not retained.
#[derive(Clone, Copy, Debug)]
pub struct ToolResultOutputStats {
    pub utf8_bytes: usize,
    pub line_count: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthEnvTelemetryMetadata {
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
    metrics_base: OnceLock<Arc<[KeyValue]>>,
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

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        conversation_id: ThreadId,
        model: &str,
        slug: &str,
        account_id: Option<String>,
        account_email: Option<String>,
        auth_mode: Option<AuthMode>,
        originator: String,
        log_user_prompts: bool,
        terminal_type: String,
        session_source: SessionSource,
    ) -> SessionTelemetry {
        Self {
            metadata: SessionTelemetryMetadata {
                conversation_id,
                auth_mode: auth_mode.map(|_| "Chatgpt".to_string()),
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
            metrics_base: OnceLock::new(),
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

}
