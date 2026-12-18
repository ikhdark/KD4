mod tools;
mod transport;

use crate::events::emission::log_and_trace_event;
use crate::events::emission::log_event;
use crate::events::emission::trace_event;
use crate::metrics::MetricTags;
use crate::metrics::MetricsClient;
use crate::metrics::MetricsConfig;
use crate::metrics::MetricsError;
use crate::metrics::PLUGIN_INSTALL_ELICITATION_SENT_METRIC;
use crate::metrics::PLUGIN_INSTALL_SUGGESTION_METRIC;
use crate::metrics::Result as MetricsResult;
use crate::metrics::STARTUP_PHASE_DURATION_METRIC;
use crate::metrics::SessionMetricTagValues;
use crate::metrics::TURN_TTFT_DURATION_METRIC;
use crate::metrics::runtime_metrics::RuntimeMetricsSummary;
use crate::metrics::timer::Timer;
use crate::provider::OtelProvider;
use crate::sanitize_metric_tag_value;
use codex_protocol::auth::AuthMode;
use codex_protocol::ThreadId;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::SandboxPolicy;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::user_input::UserInput;
use opentelemetry::KeyValue;
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

/// Output dimensions recorded by tool-result events; the body is not retained.
#[derive(Clone, Copy, Debug)]
pub struct ToolResultOutputStats {
    pub utf8_bytes: usize,
    pub line_count: usize,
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
            metrics_use_metadata_tags: true,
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
}
