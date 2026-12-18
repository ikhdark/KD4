//! Shared client capabilities and initialize metadata. `remote::initialize` owns
//! the wire handshake and validates remote fields before this common projection.

use codex_app_server_protocol_types::ClientInfo;
use codex_app_server_protocol_types::InitializeCapabilities;
use codex_app_server_protocol_types::InitializeParams;
use codex_app_server_protocol_types::Result as JsonRpcResult;
use codex_app_server_protocol_types::ServerBuildInfo;
use codex_app_server_protocol_types::ServerCapabilities;
use codex_app_server_protocol_types::ServerLocalWatermark;
use codex_app_server_protocol_types::ServerRuntimeWarning;

/// Initialize metadata retained uniformly by embedded and remote transports.
///
/// The raw result remains available because remote paths may use a different
/// platform's absolute-path syntax, which cannot be safely deserialized into
/// this process's platform-specific path type.
#[derive(Debug, Clone)]
pub struct AppServerInitializeResponse {
    raw: JsonRpcResult,
    user_agent: Option<String>,
    codex_home: Option<String>,
    build_info: Option<ServerBuildInfo>,
    runtime_warnings: Vec<ServerRuntimeWarning>,
    server_capabilities: Option<ServerCapabilities>,
    local_watermark: Option<ServerLocalWatermark>,
}

impl AppServerInitializeResponse {
    pub(crate) fn from_json(raw: JsonRpcResult) -> Self {
        let user_agent = raw
            .get("userAgent")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let codex_home = raw
            .get("codexHome")
            .and_then(serde_json::Value::as_str)
            .filter(|codex_home| !codex_home.is_empty())
            .map(str::to_string);
        let build_info = raw
            .get("buildInfo")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok());
        let runtime_warnings = raw
            .pointer("/runtimeInfo/warnings")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default();
        let server_capabilities = raw
            .get("serverCapabilities")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok());
        let local_watermark = raw
            .get("localWatermark")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok());

        Self {
            raw,
            user_agent,
            codex_home,
            build_info,
            runtime_warnings,
            server_capabilities,
            local_watermark,
        }
    }

    pub fn raw(&self) -> &JsonRpcResult {
        &self.raw
    }

    pub fn user_agent(&self) -> Option<&str> {
        self.user_agent.as_deref()
    }

    pub fn server_version(&self) -> Option<&str> {
        let (_, rest) = self.user_agent()?.split_once('/')?;
        rest.split_whitespace().next()
    }

    pub fn codex_home(&self) -> Option<&str> {
        self.codex_home.as_deref()
    }

    pub fn build_info(&self) -> Option<&ServerBuildInfo> {
        self.build_info.as_ref()
    }

    pub fn runtime_info(&self) -> Option<&serde_json::Value> {
        self.raw.get("runtimeInfo")
    }

    pub fn runtime_warnings(&self) -> &[ServerRuntimeWarning] {
        &self.runtime_warnings
    }

    pub fn server_capabilities(&self) -> Option<&ServerCapabilities> {
        self.server_capabilities.as_ref()
    }

    pub fn local_watermark(&self) -> Option<&ServerLocalWatermark> {
        self.local_watermark.as_ref()
    }
}

pub fn format_runtime_warning(warning: &ServerRuntimeWarning) -> String {
    match warning.action.as_deref() {
        Some(action) => format!(
            "App-server warning [{}]: {}\nSuggested action: {action}",
            warning.code, warning.message
        ),
        None => format!("App-server warning [{}]: {}", warning.code, warning.message),
    }
}

pub(super) fn initialize_params(
    client_name: &str,
    client_version: &str,
    experimental_api: bool,
    mcp_server_openai_form_elicitation: bool,
    opt_out_notification_methods: &[String],
    file_change_effects: bool,
) -> InitializeParams {
    InitializeParams {
        client_info: ClientInfo {
            name: client_name.to_string(),
            title: None,
            version: client_version.to_string(),
        },
        capabilities: Some(InitializeCapabilities {
            experimental_api,
            request_attestation: false,
            opt_out_notification_methods: (!opt_out_notification_methods.is_empty())
                .then(|| opt_out_notification_methods.to_vec()),
            mcp_server_openai_form_elicitation,
            file_change_effects,
            stdio_reattach: false,
        }),
    }
}
