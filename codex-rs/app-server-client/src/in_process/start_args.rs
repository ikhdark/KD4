//! Owns the options an embedder supplies to start the in-process server.

use std::sync::Arc;

use codex_app_server::in_process::InProcessStartArgs;
use codex_app_server::in_process::LogDbLayer;
use codex_app_server::in_process::StateDbHandle;
use codex_app_server_protocol_types::ConfigWarningNotification;
use codex_app_server_protocol_types::InitializeParams;
use codex_arg0::Arg0DispatchPaths;
use codex_config::CloudConfigBundleLoader;
use codex_config::LoaderOverrides;
use codex_config::thread_config_loader_for_endpoint;
use codex_core::config::Config;
use codex_exec_server::EnvironmentManager;
use codex_protocol::protocol::SessionSource;
use toml::Value as TomlValue;

use super::super::initialize_params;

#[derive(Clone)]
pub struct InProcessClientStartArgs {
    /// Resolved argv0 dispatch paths used by command execution internals.
    pub arg0_paths: Arg0DispatchPaths,
    /// Shared config used to initialize app-server runtime.
    pub config: Arc<Config>,
    /// CLI config overrides that are already parsed into TOML values.
    pub cli_overrides: Vec<(String, TomlValue)>,
    /// Loader override knobs used by config API paths.
    pub loader_overrides: LoaderOverrides,
    /// Whether config API paths should reject unknown config fields.
    pub strict_config: bool,
    /// Preloaded cloud config bundle provider.
    pub cloud_config_bundle: CloudConfigBundleLoader,
    /// SQLite log writer shared with thread deletion.
    pub log_db: Option<LogDbLayer>,
    /// Process-wide SQLite state handle shared with the embedded app-server.
    pub state_db: Option<StateDbHandle>,
    /// Environment manager used by core execution and filesystem operations.
    pub environment_manager: Arc<EnvironmentManager>,
    /// Additional startup warnings emitted after initialize succeeds.
    ///
    /// Warnings already present on [`Config::startup_warnings`] are added by
    /// the client so embedders do not need to register them independently.
    pub config_warnings: Vec<ConfigWarningNotification>,
    /// Session source recorded in app-server thread metadata.
    pub session_source: SessionSource,
    /// Client name reported during initialize.
    pub client_name: String,
    /// Client version reported during initialize.
    pub client_version: String,
    /// Whether experimental APIs are requested at initialize time.
    pub experimental_api: bool,
    /// Whether MCP servers may send `openai/form` elicitation requests.
    pub mcp_server_openai_form_elicitation: bool,
    /// Notification methods this client opts out of receiving.
    pub opt_out_notification_methods: Vec<String>,
    /// Whether completed file changes should carry settled before/after file bodies.
    pub file_change_effects: bool,
    /// Capacity for command/event channels and dispatched requests awaiting replies
    /// (clamped to at least 1). Excess requests receive a retryable overload error.
    /// Zero selects one. Startup rejects capacities above Tokio's MAX_PERMITS minus the eight control slots.
    pub channel_capacity: usize,
}

fn runtime_config_warnings(
    config: &Config,
    additional_warnings: Vec<ConfigWarningNotification>,
) -> Vec<ConfigWarningNotification> {
    let mut warnings = config
        .startup_warnings
        .iter()
        .map(|warning| ConfigWarningNotification {
            summary: warning.clone(),
            details: None,
            path: None,
            range: None,
        })
        .collect::<Vec<_>>();
    warnings.extend(additional_warnings);
    warnings
}

impl InProcessClientStartArgs {
    /// Builds initialize params from caller-provided metadata.
    pub fn initialize_params(&self) -> InitializeParams {
        initialize_params(
            &self.client_name,
            &self.client_version,
            self.experimental_api,
            self.mcp_server_openai_form_elicitation,
            &self.opt_out_notification_methods,
            self.file_change_effects,
        )
    }

    pub(super) fn into_runtime_start_args(self) -> InProcessStartArgs {
        let initialize = self.initialize_params();
        let thread_config_loader = thread_config_loader_for_endpoint(
            self.config.experimental_thread_config_endpoint.as_deref(),
        );
        let config_warnings = runtime_config_warnings(&self.config, self.config_warnings);
        InProcessStartArgs {
            arg0_paths: self.arg0_paths,
            config: self.config,
            cli_overrides: self.cli_overrides,
            loader_overrides: self.loader_overrides,
            strict_config: self.strict_config,
            cloud_config_bundle: self.cloud_config_bundle,
            thread_config_loader,
            log_db: self.log_db,
            state_db: self.state_db,
            environment_manager: self.environment_manager,
            config_warnings,
            session_source: self.session_source,
            initialize,
            channel_capacity: self.channel_capacity,
        }
    }
}
