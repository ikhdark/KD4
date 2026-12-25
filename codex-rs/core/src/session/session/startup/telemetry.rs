//! Owns the telemetry identity of a session and its start event.

use std::collections::HashMap;

use codex_config::McpServerConfig;
use codex_login::CodexAuth;
use codex_login::auth_env_telemetry::collect_auth_env_telemetry;
use codex_model_provider_info::OPENAI_PROVIDER_NAME;
use codex_otel::SessionTelemetry;
use codex_protocol::ThreadId;
use codex_protocol::config_types::ReasoningSummary as ReasoningSummaryConfig;
use codex_protocol::openai_models::ModelInfo;
use codex_terminal_detection::user_agent;

use crate::config::Config;
use crate::session::session::SessionConfiguration;

pub(super) fn start_session_telemetry(
    thread_id: ThreadId,
    config: &Config,
    session_configuration: &SessionConfiguration,
    startup_model_info: &ModelInfo,
    auth: Option<&CodexAuth>,
    mcp_servers: &HashMap<String, McpServerConfig>,
) -> SessionTelemetry {
    let auth_mode = auth.map(CodexAuth::auth_mode);
    let account_id = auth.and_then(CodexAuth::get_account_id);
    let account_email = auth.and_then(CodexAuth::get_account_email);
    let originator = session_configuration.originator.clone();
    let terminal_type = user_agent();
    let session_model = session_configuration.model.clone();
    let auth_env_telemetry = collect_auth_env_telemetry();
    let mut session_telemetry = SessionTelemetry::new(
        thread_id,
        session_model.as_str(),
        session_model.as_str(),
        account_id.clone(),
        account_email.clone(),
        auth_mode,
        originator.clone(),
        config.otel.log_user_prompt,
        terminal_type.clone(),
        session_configuration.session_source.clone(),
    )
    .with_auth_env(auth_env_telemetry.to_otel_metadata());
    if let Some(service_name) = session_configuration.metrics_service_name.as_deref() {
        session_telemetry = session_telemetry.with_metrics_service_name(service_name);
    }
    config.features.emit_metrics(|feature, enabled| {
        session_telemetry.counter(
            "codex.feature.state",
            /*inc*/ 1,
            &[("feature", feature), ("value", &enabled.to_string())],
        );
    });
    session_telemetry.conversation_starts(
        OPENAI_PROVIDER_NAME,
        session_configuration.model_reasoning_effort.clone(),
        config
            .model_reasoning_summary
            .unwrap_or(ReasoningSummaryConfig::Auto),
        startup_model_info.resolved_context_window(),
        startup_model_info.auto_compact_token_limit(),
        config.permissions.approval_policy.value(),
        config
            .permissions
            .legacy_sandbox_policy(session_configuration.cwd().as_path()),
        mcp_servers.keys().map(String::as_str).collect(),
    );
    session_telemetry
}
