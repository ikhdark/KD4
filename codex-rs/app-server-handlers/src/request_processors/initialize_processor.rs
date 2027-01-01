use std::sync::atomic::AtomicBool;


use http::HeaderValue;
use codex_analytics::AppServerRpcTransport;
use codex_app_server_config::config_warnings::collect_config_warnings;
use codex_app_server_config::config_warnings::config_warning_from_error;
use codex_app_server_config::config_warnings::restart_required_warning;
use codex_app_server_protocol_types::ServerLocalWatermark;
use codex_app_server_protocol_types::schema_support::SERVER_NOTIFICATION_METADATA;
use codex_login::default_client::SetOriginatorError;
use codex_login::default_client::get_codex_user_agent;
use codex_login::default_client::set_default_client_residency_requirement;
use codex_login::default_client::set_default_originator_with_user_agent_suffix;

use super::AnalyticsEventsClient;
use super::Arc;
use super::ClientInfo;
use super::ClientRequest;
use super::Config;
use super::ConfigWarningNotification;
use super::ConnectionId;
use super::ConnectionRequestId;
use super::InitializeParams;
use super::InitializeResponse;
use super::JSONRPCErrorError;
use super::OutgoingMessageSender;
use super::RequestId;
use super::Result;
use super::ServerNotification;
use super::invalid_request;
use codex_rollout::StateDbHandle;
use crate::unreadable_rollout_notice::unreadable_rollout_notice;
use codex_app_server_rpc::connection_session::ConnectionSessionState;
use codex_app_server_rpc::connection_session::InitializedConnectionSessionState;

const NON_ORIGINATING_CLIENT_NAMES: &[&str] = &["codex-backend"];
const LOCAL_WATERMARK_VERSION: &str = "kd4";
const LOCAL_WATERMARK_LABEL: &str = "Codex KD4";

/// FNV-1a: tells client names apart in the log without printing them.
fn client_info_key(name: &str) -> u64 {
    name.bytes().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

#[derive(Clone)]
pub(crate) struct InitializeRequestProcessor {
    outgoing: Arc<OutgoingMessageSender>,
    analytics_events_client: AnalyticsEventsClient,
    config: Arc<Config>,
    config_manager: crate::config_manager::ConfigManager,
    startup_notices: Arc<Vec<ConfigWarningNotification>>,
    state_db: Option<StateDbHandle>,
    rpc_transport: AppServerRpcTransport,
}

impl InitializeRequestProcessor {
    pub(crate) fn new(
        outgoing: Arc<OutgoingMessageSender>,
        analytics_events_client: AnalyticsEventsClient,
        config: Arc<Config>,
        config_manager: crate::config_manager::ConfigManager,
        startup_notices: Vec<ConfigWarningNotification>,
        state_db: Option<StateDbHandle>,
        rpc_transport: AppServerRpcTransport,
    ) -> Self {
        Self {
            outgoing,
            analytics_events_client,
            config,
            config_manager,
            startup_notices: Arc::new(startup_notices),
            state_db,
            rpc_transport,
        }
    }

    pub(crate) async fn initialize(
        &self,
        connection_id: ConnectionId,
        request_id: RequestId,
        params: InitializeParams,
        session: &ConnectionSessionState,
        // `Some(...)` means the caller wants initialize to immediately mark the
        // connection outbound-ready. Websocket JSON-RPC calls pass `None` so
        // lib.rs can deliver connection-scoped initialize notifications first.
        outbound_initialized: Option<&AtomicBool>,
    ) -> Result<bool, JSONRPCErrorError> {
        let connection_request_id = ConnectionRequestId {
            connection_id,
            request_id,
        };
        if session.initialized() {
            return Err(invalid_request("Already initialized"));
        }

        if params.capabilities.as_ref()
            .and_then(|capabilities| capabilities.opt_out_notification_methods.as_ref())
            .is_some_and(|methods| methods.len() > 256 || methods.iter().any(|method| method.len() > 1024))
        {
            return Err(invalid_request("initialize notification opt-outs exceed the count or method-size limit"));
        }
        // Snapshot runtime features before any initialization side effects.
        let current_config = self.config_manager.load_latest_config(None).await
            .map_err(|error| super::internal_error(format!("failed to load initialize configuration: {error}")))?;
        let analytics_initialize_params = params.clone();
        let capabilities = params.capabilities.unwrap_or_default();
        let is_remote_control = self.outgoing.connection_is_remote_control(connection_id).await;
        let request_attestation = capabilities.request_attestation;
        let supports_openai_form_elicitation = capabilities.mcp_server_openai_form_elicitation;
        let opt_out_notification_methods = capabilities
            .opt_out_notification_methods
            .unwrap_or_default();
        let thread_settings_update_correlation = !opt_out_notification_methods.iter().any(|method| {
            matches!(
                method.as_str(),
                "thread/settings/updated" | "thread/settings/updateRejected"
            )
        });
        let ClientInfo {
            name,
            title: _title,
            version,
        } = params.client_info;
        // Validate before committing the connection session or process identity.
        if HeaderValue::from_str(&name).is_err() {
            return Err(invalid_request(format!(
                "Invalid clientInfo.name: '{name}'. Must be a valid HTTP header value."
            )));
        }
        let originator = name.clone();
        let user_agent_suffix = format!("{name}; {version}");
        let mutates_global_identity = !NON_ORIGINATING_CLIENT_NAMES.contains(&name.as_str());
        let codex_home = self.config.codex_home.clone();
        // Publish routing capability before the synchronous session commit. A
        // canceled initializer must never expose an initialized connection with
        // stale request eligibility. Failed initialization is still not ready.
        self.outgoing
            .set_connection_capabilities(
                connection_id,
                supports_openai_form_elicitation,
                opt_out_notification_methods
                    .iter()
                    .any(|method| method == "command/exec/outputDelta"),
            )
            .await;
        let unknown_opt_out_positions: Vec<_> = opt_out_notification_methods
            .iter()
            .enumerate()
            .filter_map(|(index, method)| {
                (!SERVER_NOTIFICATION_METADATA
                    .iter()
                    .any(|notification| notification.method == method.as_str()))
                .then_some(index + 1)
            })
            .collect();
        if session
            .initialize(InitializedConnectionSessionState {
                opted_out_notification_methods: opt_out_notification_methods.into_iter().collect(),
                app_server_client_name: name.clone(),
                client_version: version,
                request_attestation,
                supports_openai_form_elicitation,
            })
            .is_err()
        {
            return Err(invalid_request("Already initialized"));
        }

        if !unknown_opt_out_positions.is_empty() {
            tracing::warn!(
                ?connection_id,
                ?unknown_opt_out_positions,
                "initialize optOutNotificationMethods contains unrecognized names (positions are one-based)"
            );
        }

        if tracing::enabled!(target: "codex_app_server::queue_origin_custody", tracing::Level::DEBUG) {
            tracing::debug!(
                target: "codex_app_server::queue_origin_custody",
                ?connection_id,
                client_info_key = client_info_key(&name),
                "initialized queue-origin connection"
            );
        }

        // Negotiate only after the session commit and before its success response.
        if capabilities.stdio_reattach {
            connection_id.enable_stdio_reattach();
        }

        if mutates_global_identity {
            // Only real client initialization may mutate process-global client metadata.
            match set_default_originator_with_user_agent_suffix(
                originator.clone(),
                user_agent_suffix,
            ) {
                Ok(()) | Err(SetOriginatorError::AlreadyInitialized) => {}
                Err(SetOriginatorError::InvalidHeaderValue) => {
                    tracing::warn!(
                        client_info_name = %name,
                        "validated clientInfo.name was rejected while setting originator"
                    );
                }
            }
        }
        self.analytics_events_client.track_initialize(
            connection_id.0,
            analytics_initialize_params,
            originator,
            self.rpc_transport,
        );
        set_default_client_residency_requirement(self.config.enforce_residency.value());
        // Relay probes and phone clients must see the same compatibility version
        // as enrollment. Keep local Desktop's development marker and model/API
        // request identity unchanged; transport origin is not client-supplied.
        let user_agent = if is_remote_control {
            codex_app_server_transport::remote_control_user_agent()
        } else {
            get_codex_user_agent()
        };
        let mut enabled_features: Vec<_> = current_config
            .features
            .enabled_features()
            .into_iter()
            .map(|feature| feature.key().to_string())
            .collect();
        enabled_features.sort();
        let runtime_info = crate::runtime_provenance::current();
        let build_warnings = if codex_app_server_protocol_types::is_desktop_client(&name) {
            crate::runtime_provenance::desktop_build_warnings(&runtime_info)
        } else {
            Vec::new()
        };
        let response = InitializeResponse {
            user_agent,
            codex_home,
            platform_family: std::env::consts::FAMILY.to_string(),
            platform_os: std::env::consts::OS.to_string(),
            build_info: Some(crate::build_info::server_build_info(
                codex_utils_build_info::BuildInfo::current(),
            )),
            runtime_info: Some(runtime_info),
            server_capabilities: Some(codex_app_server_protocol_types::ServerCapabilities {
                enabled_features: enabled_features.clone(),
                thread_settings_update_correlation: thread_settings_update_correlation.then_some(true),
                turn_start_cancellation: Some(true),
                diagnostics: Some(codex_app_server_protocol_types::ServerDiagnosticCapabilities {
                    schema_version: 1,
                    client_output_method: "diagnostics/clientOutput".into(),
                    output_lineage_version: 1,
                    runtime_journal_available: codex_protocol::timing::observations::enabled(),
                }),
            }),
            local_watermark: Some(ServerLocalWatermark {
                version: LOCAL_WATERMARK_VERSION.to_string(),
                label: LOCAL_WATERMARK_LABEL.to_string(),
                detail: "Local Codex KD4 runtime".to_string(),
            }),
        };

        self.outgoing
            .send_response(connection_request_id, response)
            .await;
        for warning in build_warnings {
            self.outgoing
                .send_server_notification_to_connections(
                    &[connection_id],
                    ServerNotification::ConfigWarning(warning),
                )
                .await;
        }

        let receipt_codex_home = self.config.codex_home.clone();
        let receipt_process_rpc_transport = match self.rpc_transport {
            AppServerRpcTransport::Stdio => "stdio",
            AppServerRpcTransport::Websocket => "socket",
            AppServerRpcTransport::InProcess => "in_process",
        };
        // Receipt publication is advisory and must not gate outbound readiness.
        // The blocking task owns publication after initialization returns.
        tokio::task::spawn_blocking(move || {
            if let Err(err) = crate::runtime_provenance::write_desktop_runtime_receipt(
                receipt_codex_home.as_path(),
                &name,
                receipt_process_rpc_transport,
                connection_id.0,
                enabled_features,
            ) {
                tracing::warn!(
                    error = %err,
                    "failed to publish app-server runtime receipt after initialization"
                );
            }
        });

        // Readiness and live bookkeeping are published together by the caller
        // under the connection's terminal admission fence.
        Ok(outbound_initialized.is_some())
    }

    pub(crate) async fn send_initialize_notifications_to_connection(
        &self,
        connection_id: ConnectionId,
    ) {
        for notification in self.initialize_notifications().await {
            self.outgoing
                .send_server_notification_to_connections(&[connection_id], notification)
                .await;
        }
    }

    pub(crate) async fn send_initialize_notifications(&self) {
        for notification in self.initialize_notifications().await {
            self.outgoing.send_server_notification(notification).await;
        }
    }

    async fn initialize_notifications(&self) -> Vec<ServerNotification> {
        let unreadable = self.state_db.as_ref().and_then(|state_db| {
            unreadable_rollout_notice(&state_db.unreadable_rollouts().borrow())
        });
        self.startup_notices
            .iter()
            .cloned()
            .chain(self.current_config_warnings().await)
            .map(ServerNotification::ConfigWarning)
            .chain(unreadable)
            .collect()
    }

    /// Read again for each client, because the files can have changed since the server started.
    async fn current_config_warnings(&self) -> Vec<ConfigWarningNotification> {
        if matches!(self.rpc_transport, AppServerRpcTransport::InProcess) {
            // The thread reports what loading the configuration found.
            return Vec::new();
        }
        let config = match self
            .config_manager
            .load_latest_config(std::env::current_dir().ok())
            .await
        {
            Ok(config) => config,
            Err(error) => return vec![config_warning_from_error(&error)],
        };
        let mut warnings = collect_config_warnings(&config).await;
        warnings.extend(restart_required_warning(&self.config, &config));
        warnings
    }

    pub(crate) fn track_initialized_request(
        &self,
        connection_id: ConnectionId,
        request_id: RequestId,
        request: &ClientRequest,
    ) {
        self.analytics_events_client
            .track_request(connection_id.0, request_id, request);
    }

    pub(crate) fn track_initialized_request_error(
        &self,
        connection_id: ConnectionId,
        request_id: RequestId,
    ) {
        self.analytics_events_client.track_error_response(
            connection_id.0,
            request_id,
            /*error_type*/ None,
        );
    }
}


