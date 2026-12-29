//! Owns the startup handshake with the embedded server: what exec asks for and
//! which of its warnings it prints.

use codex_app_server_protocol_types::ClientInfo;
use codex_app_server_protocol_types::InitializeCapabilities;
use codex_app_server_protocol_types::InitializeParams;
use codex_app_server_protocol_types::ServerRuntimeWarning;
use serde_json::Value;

/// Desktop publish/restart prompt (`publishLocalCodex`) from the app-server's
/// runtime provenance; exec has no Desktop build to publish.
/// Runtime warnings that ask for a Desktop republish or restart, which exec cannot act on.
const DESKTOP_RUNTIME_WARNING_CODES: [&str; 2] = ["localBuildDirty", "runningBinaryMismatch"];

/// Notifications that only feed streaming `item.progress` records. `--json`
/// consumers get the complete `item.completed` snapshots without them unless
/// they pass `--json-progress`; human output renders them and keeps the stream.
fn json_stream_opt_out_methods(json_mode: bool, json_progress: bool) -> Option<Vec<String>> {
    if !json_mode || json_progress {
        return None;
    }
    Some(
        [
            "item/agentMessage/delta",
            "item/commandExecution/outputDelta",
            "item/mcpToolCall/progress",
        ]
        .map(str::to_string)
        .to_vec(),
    )
}

pub(super) fn initialize_params(json_mode: bool, json_progress: bool) -> InitializeParams {
    InitializeParams {
        client_info: ClientInfo {
            name: "codex_exec".to_string(),
            title: None,
            version: env!("CARGO_PKG_VERSION").to_string(),
        },
        capabilities: Some(InitializeCapabilities {
            experimental_api: true,
            request_attestation: false,
            opt_out_notification_methods: json_stream_opt_out_methods(json_mode, json_progress),
            mcp_server_openai_form_elicitation: false,
            // Only the JSON stream publishes settled file bodies to its consumer.
            file_change_effects: json_mode,
            stdio_reattach: false,
        }),
    }
}

pub(super) fn print_runtime_warnings(initialize_response: Option<&Value>) {
    let warnings: Vec<ServerRuntimeWarning> = initialize_response
        .and_then(|response| response.pointer("/runtimeInfo/warnings"))
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    for warning in warnings
        .iter()
        .filter(|warning| !DESKTOP_RUNTIME_WARNING_CODES.contains(&warning.code.as_str()))
    {
        eprintln!("{}", format_runtime_warning(warning));
    }
}

fn format_runtime_warning(warning: &ServerRuntimeWarning) -> String {
    match warning.action.as_deref() {
        Some(action) => format!(
            "App-server warning [{}]: {}\nSuggested action: {action}",
            warning.code, warning.message
        ),
        None => format!("App-server warning [{}]: {}", warning.code, warning.message),
    }
}
