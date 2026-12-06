use crate::connection_rpc_gate::ConnectionRpcGate;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::attestation::app_server_attestation_provider;
use crate::config_manager::ConfigManager;
use crate::error_code::internal_error;
use crate::error_code::invalid_request;
use crate::extensions::app_server_extension_event_sink;
use crate::extensions::thread_extensions;
use crate::fs_watch::FsWatchManager;
use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::ConnectionRequestId;
use crate::outgoing_message::OutgoingMessageSender;
use crate::outgoing_message::RequestContext;
use crate::request_processors::AccountRequestProcessor;
use crate::request_processors::AppsRequestProcessor;
use crate::request_processors::CatalogRequestProcessor;
use crate::request_processors::CommandExecRequestProcessor;
use crate::request_processors::ConfigRequestProcessor;
use crate::request_processors::EnvironmentRequestProcessor;
use crate::request_processors::ExternalAgentConfigRequestProcessor;
use crate::request_processors::FeedbackRequestProcessor;
use crate::request_processors::FsRequestProcessor;
use crate::request_processors::InitializeRequestProcessor;
use crate::request_processors::MarketplaceRequestProcessor;
use crate::request_processors::McpRequestProcessor;
use crate::request_processors::PendingThreadUnloads;
use crate::request_processors::PluginRequestProcessor;
use crate::request_processors::ProcessExecRequestProcessor;
use crate::request_processors::ProjectRequestProcessor;
use crate::request_processors::QueueOrigin;
use crate::request_processors::RemoteControlRequestProcessor;
use crate::request_processors::SearchRequestProcessor;
use crate::request_processors::ThreadQueueRequestProcessor;
use crate::request_processors::ThreadRequestProcessor;
use crate::request_processors::TurnRequestProcessor;
use crate::request_processors::WindowsSandboxRequestProcessor;
use crate::request_processors::git_diff_to_remote_response;
use crate::request_serialization::QueuedInitializedRequest;
use crate::request_serialization::RequestAdmission;
use crate::request_serialization::RequestSerializationAccess;
use crate::request_serialization::RequestSerializationQueueKey;
use crate::request_serialization::RequestSerializationQueues;
use crate::request_serialization::ThreadPreparationIdentity;
use crate::skills_watcher::SkillsWatcher;
use crate::thread_state::ConnectionCapabilities;
use crate::thread_state::DirectTurnStartCancellation;
use crate::thread_state::DirectTurnStartRegistration;
use crate::thread_state::ThreadStateManager;
use crate::transport::AppServerTransport;
use crate::transport::RemoteControlHandle;
use codex_analytics::AnalyticsEventsClient;
use codex_analytics::AppServerRpcTransport;
use codex_app_server_transport::serialized_request_bytes_up_to;
use codex_app_server_protocol_types::ClientNotification;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::ClientRequestSerializationScope;
use codex_app_server_protocol_types::ClientResponsePayload;
use codex_app_server_protocol_types::ConfigWarningNotification;
use codex_app_server_protocol_types::ExperimentalApi;
use codex_app_server_protocol_types::JSONRPCError;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::JSONRPCNotification;
use codex_app_server_protocol_types::JSONRPCRequest;
use codex_app_server_protocol_types::JSONRPCResponse;
use codex_app_server_protocol_types::OverloadReason;
use codex_app_server_protocol_types::TurnStartCancelResponse;
use codex_app_server_protocol_types::TurnStartCancelStatus;
use codex_app_server_protocol_types::experimental_required_message;
use codex_app_server_protocol_types::overloaded_error;
use codex_arg0::Arg0DispatchPaths;
use codex_builtin_extensions::BuiltinExtensionDependencies;
use codex_chatgpt::workspace_settings;
use codex_core::ThreadManager;
use codex_core::config::Config;
use codex_exec_server::EnvironmentManager;
use codex_feedback::CodexFeedback;
use codex_home::CodexHomeUserInstructionsProvider;
use codex_login::AuthManager;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::W3cTraceContext;
use codex_rollout::StateDbHandle;
use codex_state::log_db::LogDbLayer;
use futures::FutureExt;
use std::panic::AssertUnwindSafe;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::models_refresh_worker::ModelsRefreshWorker;

const SERIALIZED_REQUEST_QUEUE_FULL_MESSAGE: &str = "Serialized request queue is full";
const THREAD_PATH_PREPARATION_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);
const LOGGED_NOTIFICATION_METHOD_BYTES: usize = 128;
const MAX_CONTROL_REQUEST_BYTES: usize = 64 * 1024;
const MAX_ORDINARY_REQUEST_BYTES: usize = 16 * 1024 * 1024;
// Match the transport's ID bound for rejections. Rejected requests never
// retain a large caller-supplied method or trace in the reserved error lane.
const MAX_RAW_REJECTION_METADATA_BYTES: usize = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
struct NotificationLogMetadata {
    connection_id: ConnectionId,
    method: String,
    method_truncated: bool,
    params_present: bool,
}

fn notification_log_metadata(
    connection_id: ConnectionId,
    notification: &JSONRPCNotification,
) -> NotificationLogMetadata {
    let method_truncated = notification.method.len() > LOGGED_NOTIFICATION_METHOD_BYTES;
    let method = if method_truncated {
        let mut end = LOGGED_NOTIFICATION_METHOD_BYTES;
        while !notification.method.is_char_boundary(end) {
            end -= 1;
        }
        notification.method[..end].to_string()
    } else {
        notification.method.clone()
    };
    NotificationLogMetadata {
        connection_id,
        method,
        method_truncated,
        params_present: notification.params.is_some(),
    }
}

struct InitializedClientMetadata {
    app_server_client_name: Option<String>,
    client_version: Option<String>,
    supports_openai_form_elicitation: bool,
    rpc_gate: Arc<ConnectionRpcGate>,
    turn_start_cancellation: Option<CancellationToken>,
    direct_turn_start: Option<DirectTurnStartRegistration>,
    direct_turn_start_cancel: Option<DirectTurnStartCancellation>,
    mobile_observation_id: Option<String>,
    prepared_thread_id: Option<ThreadId>,
}

fn serialized_request_queue_overloaded() -> JSONRPCErrorError {
    overloaded_error(
        OverloadReason::SerializedRequestQueue,
        SERIALIZED_REQUEST_QUEUE_FULL_MESSAGE,
    )
}

fn bounded_decode_diagnostic(error: impl std::fmt::Display, fallback: &'static str) -> String {
    struct BoundedString(String);

    impl std::fmt::Write for BoundedString {
        fn write_str(&mut self, value: &str) -> std::fmt::Result {
            // Even worst-case JSON escaping keeps this diagnostic small.
            const MAX_BYTES: usize = 4096;
            if value.len() > MAX_BYTES.saturating_sub(self.0.len()) {
                return Err(std::fmt::Error);
            }
            self.0.push_str(value);
            Ok(())
        }
    }

    let mut text = BoundedString(String::new());
    if std::fmt::write(&mut text, format_args!("{error}")).is_ok() {
        text.0
    } else {
        fallback.to_string()
    }
}

fn unknown_client_request(method: &str) -> JSONRPCErrorError {
    crate::error_code::method_not_found(bounded_decode_diagnostic(
        format_args!("Unknown method: {method}"),
        "Unknown method",
    ))
}

fn deserialize_client_request(request: JSONRPCRequest) -> Result<ClientRequest, JSONRPCErrorError> {
    let invalid_file_target = matches!(request.method.as_str(), "fs/readFile" | "fs/readFileRange")
        && request.params.as_ref().and_then(|params| params.get("path"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|path| !std::path::Path::new(path).is_absolute());
    ClientRequest::decode_jsonrpc(request).map_err(|error| match error {
        codex_app_server_protocol_types::ClientRequestDecodeError::UnknownMethod(method) => {
            unknown_client_request(&method)
        }
        codex_app_server_protocol_types::ClientRequestDecodeError::InvalidParams { .. } => {
            if invalid_file_target {
                let mut error = crate::error_code::invalid_params(
                    "path must be absolute in the selected host environment; use the host-provided path, not its display label",
                );
                error.data = Some(serde_json::json!({
                    "reason": "fsPathRequiresHostAbsolutePath",
                    "retryable": false,
                }));
                return error;
            }
            crate::error_code::invalid_params(bounded_decode_diagnostic(error, "Invalid parameters"))
        }
    })
}

fn start_raw_request_admission(operation: &str) -> codex_protocol::timing::observations::Span {
    codex_protocol::timing::observations::Span::start(
        if operation.starts_with("local:") {
            "local_rpc_admission"
        } else {
            "mobile_rpc_admission"
        },
        "",
        "",
        operation,
        serde_json::json!({"boundary":"decode_and_dispatch_not_handler_completion"}),
    )
}

fn finish_raw_request_admission(
    observation: Option<codex_protocol::timing::observations::Span>,
    result: Result<(), &JSONRPCErrorError>,
    unimplemented_method: Option<String>,
) {
    if let Some(observation) = observation {
        let error_code = result.as_ref().err().map(|error| error.code);
        let mut facts = serde_json::json!({"error_code":error_code});
        if error_code == Some(-32601) {
            facts["unimplemented_method"] = serde_json::json!(unimplemented_method);
        }
        observation.finish(
            if result.is_ok() { "dispatched_or_initialized" } else { "rejected" },
            facts,
        );
    }
}

pub struct MessageProcessor {
    draining: AtomicBool,
    outgoing: Arc<OutgoingMessageSender>,
    models_refresh_worker: ModelsRefreshWorker,
    skills_watcher: Arc<SkillsWatcher>,
    pub(crate) account_processor: AccountRequestProcessor,
    apps_processor: AppsRequestProcessor,
    catalog_processor: CatalogRequestProcessor,
    command_exec_processor: CommandExecRequestProcessor,
    process_exec_processor: ProcessExecRequestProcessor,
    config_processor: ConfigRequestProcessor,
    environment_processor: EnvironmentRequestProcessor,
    external_agent_config_processor: ExternalAgentConfigRequestProcessor,
    feedback_processor: FeedbackRequestProcessor,
    fs_processor: FsRequestProcessor,
    pub(crate) initialize_processor: InitializeRequestProcessor,
    marketplace_processor: MarketplaceRequestProcessor,
    mcp_processor: McpRequestProcessor,
    plugin_processor: PluginRequestProcessor,
    project_processor: ProjectRequestProcessor,
    remote_control_processor: RemoteControlRequestProcessor,
    search_processor: SearchRequestProcessor,
    pub(crate) thread_processor: ThreadRequestProcessor,
    pub(crate) thread_manager: Arc<ThreadManager>,
    turn_processor: TurnRequestProcessor,
    thread_queue_processor: ThreadQueueRequestProcessor,
    bug_worker_shutdown: CancellationToken,
    windows_sandbox_processor: WindowsSandboxRequestProcessor,
    request_serialization_queues: RequestSerializationQueues,
    _managed_root_admission_reclaimer: codex_utils_pty::ManagedRootAdmissionReclaimerGuard,
}

use codex_app_server_rpc::connection_session::ConnectionSessionState;

pub struct MessageProcessorArgs {
    pub outgoing: Arc<OutgoingMessageSender>,
    pub analytics_events_client: AnalyticsEventsClient,
    pub arg0_paths: Arg0DispatchPaths,
    pub config: Arc<Config>,
    pub config_manager: ConfigManager,
    pub environment_manager: Arc<EnvironmentManager>,
    pub feedback: CodexFeedback,
    pub log_db: Option<LogDbLayer>,
    pub state_db: Option<StateDbHandle>,
    pub config_warnings: Vec<ConfigWarningNotification>,
    pub session_source: SessionSource,
    pub auth_manager: Arc<AuthManager>,
    pub installation_id: String,
    pub rpc_transport: AppServerRpcTransport,
    pub remote_control_handle: Option<RemoteControlHandle>,
    pub plugin_startup_tasks: crate::PluginStartupTasks,
}

// These handlers can transfer effects to blocking/durable owners. Keep their
// publication and reconciliation in the serialized request owner.
fn request_retains_settlement(request: &ClientRequest) -> bool {
    matches!(request,
            ClientRequest::ConfigValueWrite { .. } | ClientRequest::ConfigBatchWrite { .. }
            | ClientRequest::SkillsExtraRootsSet { .. } | ClientRequest::SkillsConfigWrite { .. }
            | ClientRequest::PluginInstall { .. } | ClientRequest::PluginUninstall { .. }
            | ClientRequest::PluginShareSave { .. }
            | ClientRequest::PluginShareCheckout { .. } | ClientRequest::PluginShareDelete { .. }
            | ClientRequest::MarketplaceAdd { .. } | ClientRequest::MarketplaceRemove { .. }
            | ClientRequest::ThreadStart { .. } | ClientRequest::ThreadFork { .. }
            | ClientRequest::ThreadResume { .. } | ClientRequest::ThreadInjectItems { .. })
            // Durable enable must settle live publication after committing.
            // Durable disable can retire this very connection before saving.
            || matches!(request, ClientRequest::RemoteControlEnable { params, .. }
                if !params.as_ref().is_some_and(|params| params.ephemeral))
            || matches!(request, ClientRequest::RemoteControlDisable { params, .. }
                if !params.as_ref().is_some_and(|params| params.ephemeral))
}

async fn observe_request_until_disconnect<T>(
    cancellation: &CancellationToken,
    retain_settlement: bool,
    future: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled(), if !retain_settlement => None,
        result = future => Some(result),
    }
}

#[cfg(test)]
mod share_settlement_tests {
    use super::*;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn admitted_share_finalize_keeps_local_settlement_after_disconnect() {
        let home = tempfile::tempdir().unwrap();
        let request: ClientRequest = serde_json::from_value(serde_json::json!({
            "id": 1, "method": "plugin/share/save", "params": { "pluginPath": home.path() }
        })).unwrap();
        let retain = request_retains_settlement(&request);
        let gate = Arc::new(ConnectionRpcGate::new());
        let cancellation = gate.cancellation_token();
        let (finalized, finalization) = oneshot::channel();
        let (response, blocked) = oneshot::channel();
        let (outcome_tx, outcome_rx) = oneshot::channel();
        let queued = QueuedInitializedRequest::new_with_estimated_bytes(
            Arc::clone(&gate), 0,
            async move {
                let settlement = observe_request_until_disconnect(&cancellation, retain, async {
                    finalized.send(()).unwrap();
                    blocked.await.unwrap();
                }).await;
                outcome_tx.send(settlement).unwrap();
            },
        ).retain_settlement(retain);
        let task = tokio::spawn(queued.run());
        tokio::time::timeout(std::time::Duration::from_secs(5), finalization).await.unwrap().unwrap();
        gate.close().await;
        response.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), task).await.unwrap().unwrap();
        assert_eq!(outcome_rx.await.unwrap(), Some(()), "admitted mutation lost its local settlement");
        assert_eq!(gate.shutdown().await, 0);
        assert_eq!(
            observe_request_until_disconnect(&gate.cancellation_token(), false, async {}).await,
            None,
            "ordinary requests still observe disconnect",
        );
    }
}

impl MessageProcessor {
    pub fn subscribe_thread_created(&self) -> tokio::sync::broadcast::Receiver<codex_protocol::ThreadId> {
        self.thread_manager.subscribe_thread_created()
    }

    pub fn subscribe_running_turn_count(&self) -> tokio::sync::watch::Receiver<usize> {
        self.thread_processor
            .thread_watch_manager
            .subscribe_running_turn_count()
    }

    pub async fn handle_thread_created_event(
        &self,
        event: Result<codex_protocol::ThreadId, tokio::sync::broadcast::error::RecvError>,
        connection_ids: Vec<ConnectionId>,
    ) -> bool {
        self.thread_processor
            .handle_thread_created_event(event, connection_ids)
            .await
    }

    pub async fn send_initialize_notifications(&self) {
        self.initialize_processor
            .send_initialize_notifications()
            .await;
    }

    pub async fn send_initialize_notifications_to_connection(&self, connection_id: ConnectionId) {
        self.initialize_processor
            .send_initialize_notifications_to_connection(connection_id)
            .await;
    }

    pub async fn connection_initialized(
        &self,
        connection_id: ConnectionId,
        session: &ConnectionSessionState,
    ) {
        self.thread_processor
            .thread_state_manager
            .connection_initialized(
                connection_id,
                ConnectionCapabilities {
                    request_attestation: session.request_attestation(),
                    experimental_api: session.experimental_api_enabled(),
                },
                &session.rpc_gate,
                || {},
            )
            .await;
    }

    pub async fn cancel_active_login(&self) {
        self.account_processor.cancel_active_login().await;
    }

    pub async fn clear_all_listeners(&self) {
        self.thread_processor
            .thread_state_manager
            .clear_all_listeners()
            .await;
    }

    pub async fn shutdown_threads(&self) {
        self.thread_processor.shutdown_threads().await;
    }

    pub async fn shutdown_threads_with_result(&self) -> std::io::Result<()> {
        self.thread_processor.shutdown_threads_with_result().await
    }

    pub async fn wait_for_background_tasks(&self) {
        self.thread_processor.wait_for_background_tasks().await;
    }

    /// Create a new `MessageProcessor`, retaining a handle to the outgoing
    /// `Sender` so handlers can enqueue messages to be written to stdout.
    pub fn new(args: MessageProcessorArgs) -> Self {
        let MessageProcessorArgs {
            outgoing,
            analytics_events_client,
            arg0_paths: _,
            config,
            config_manager,
            environment_manager,
            feedback,
            log_db,
            state_db,
            config_warnings,
            session_source,
            auth_manager,
            installation_id,
            rpc_transport,
            remote_control_handle,
            plugin_startup_tasks,
        } = args;
        let bug_worker_shutdown = CancellationToken::new();
        let thread_state_manager = ThreadStateManager::new();
        // The thread store is intentionally process-scoped. Config reloads can
        // affect per-thread behavior, but they must not move newly started,
        // resumed, or forked threads to a different persistence backend/root.
        let thread_store = codex_core::thread_store_from_config(config.as_ref(), state_db.clone());
        let environment_manager_for_requests = Arc::clone(&environment_manager);
        let environment_manager_for_extensions = Arc::clone(&environment_manager);
        let thread_manager = Arc::new({
            ThreadManager::new(
                config.as_ref(),
                auth_manager.clone(),
                session_source.clone(),
                environment_manager,
                thread_extensions(
                    app_server_extension_event_sink(outgoing.clone(), thread_state_manager.clone()),
                    BuiltinExtensionDependencies {
                        auth_manager: auth_manager.clone(),
                        environment_manager: Arc::clone(&environment_manager_for_extensions),
                        session_source,
                    },
                ),
                Arc::new(CodexHomeUserInstructionsProvider::new(
                    config.codex_home.clone(),
                )),
                Some(analytics_events_client.clone()),
                Arc::clone(&thread_store),
                codex_core::local_agent_graph_store_from_state_db(state_db.as_ref()),
                installation_id,
                Some(app_server_attestation_provider(
                    outgoing.clone(),
                    thread_state_manager.clone(),
                )),
            )
        });
        let models_manager = thread_manager.get_models_manager();
        let models_refresh_worker =
            crate::models_refresh_worker::spawn(&models_manager, config.http_client_factory());
        thread_manager
            .plugins_manager()
            .set_analytics_events_client(analytics_events_client.clone());
        let skills_watcher = SkillsWatcher::new(thread_manager.skills_service(), outgoing.clone());

        let pending_thread_unloads = Arc::new(PendingThreadUnloads::default());
        let eviction_authority = Arc::clone(&pending_thread_unloads);
        let managed_root_admission_reclaimer =
            codex_utils_pty::install_managed_root_admission_reclaimer(
                Arc::new(|| -> codex_utils_pty::ManagedRootReclaimFuture {
                    Box::pin(async {
                        // Retired zero-lease snapshots drop their manager directly; allow
                        // their already-scheduled shutdown work to make progress first.
                        tokio::task::yield_now().await;
                    })
                }),
                Arc::new(move || -> codex_utils_pty::ManagedRootReclaimFuture {
                    let eviction_authority = Arc::clone(&eviction_authority);
                    Box::pin(async move {
                        eviction_authority.evict_one_eligible_and_wait().await;
                    })
                }),
            );
        let thread_watch_manager =
            crate::thread_status::ThreadWatchManager::new_with_outgoing(outgoing.clone());
        let thread_list_state_permit = Arc::new(crate::request_processors::ThreadListState::default());
        let workspace_settings_cache =
            Arc::new(workspace_settings::WorkspaceSettingsCache::default());
        let app_list_shutdown_token = CancellationToken::new();
        let account_processor = AccountRequestProcessor::new(
            auth_manager.clone(),
            Arc::clone(&thread_manager),
            outgoing.clone(),
            Arc::clone(&config),
            config_manager.clone(),
        );
        let apps_processor = AppsRequestProcessor::new(
            auth_manager.clone(),
            Arc::clone(&thread_manager),
            outgoing.clone(),
            config_manager.clone(),
            Arc::clone(&workspace_settings_cache),
            app_list_shutdown_token,
        );
        let catalog_processor = CatalogRequestProcessor::new(
            outgoing.clone(),
            Arc::clone(&skills_watcher),
            auth_manager.clone(),
            Arc::clone(&thread_manager),
            Arc::clone(&config),
            config_manager.clone(),
            Arc::clone(&workspace_settings_cache),
        );
        let command_exec_processor = CommandExecRequestProcessor::new(
            Arc::clone(&config),
            outgoing.clone(),
            config_manager.clone(),
            Arc::clone(&environment_manager_for_requests),
        );
        let process_exec_processor = ProcessExecRequestProcessor::new(
            outgoing.clone(),
            Arc::clone(&environment_manager_for_requests),
        );
        let feedback_processor = FeedbackRequestProcessor::new(
            auth_manager.clone(),
            Arc::clone(&thread_manager),
            Arc::clone(&config),
            feedback,
            log_db.clone(),
            state_db.clone(),
        );
        let initialize_processor = InitializeRequestProcessor::new(
            outgoing.clone(),
            analytics_events_client.clone(),
            Arc::clone(&config),
            config_manager.clone(),
            config_warnings.clone(),
            rpc_transport,
        );
        let marketplace_processor = MarketplaceRequestProcessor::new(
            Arc::clone(&config),
            config_manager.clone(),
            Arc::clone(&thread_manager),
        );
        let mcp_processor = McpRequestProcessor::new(
            auth_manager.clone(),
            Arc::clone(&thread_manager),
            outgoing.clone(),
            config_manager.clone(),
        );
        let plugin_processor = PluginRequestProcessor::new(
            auth_manager.clone(),
            Arc::clone(&thread_manager),
            outgoing.clone(),
            analytics_events_client.clone(),
            config_manager.clone(),
            workspace_settings_cache,
        );
        let remote_control_processor = RemoteControlRequestProcessor::new(remote_control_handle);
        let search_processor = SearchRequestProcessor::new(outgoing.clone());
        let mut thread_processor = ThreadRequestProcessor::new(
            auth_manager.clone(),
            Arc::clone(&thread_manager),
            outgoing.clone(),
            Arc::clone(&config),
            config_manager.clone(),
            Arc::clone(&thread_store),
            Arc::clone(&pending_thread_unloads),
            thread_state_manager.clone(),
            thread_watch_manager,
            Arc::clone(&thread_list_state_permit),
            state_db.clone(),
            log_db,
            Arc::clone(&skills_watcher),
            config_warnings,
        );
        let project_processor = ProjectRequestProcessor::new(
            Arc::clone(&thread_store),
            thread_state_manager.clone(),
            outgoing.clone(),
            Arc::clone(&thread_list_state_permit),
            thread_processor.background_tasks.clone(),
        );
        let turn_processor = TurnRequestProcessor::new(
            Arc::clone(&thread_manager),
            outgoing.clone(),
            analytics_events_client.clone(),
            Arc::clone(&config),
            config_manager.clone(),
            thread_state_manager,
            bug_worker_shutdown.clone(),
            thread_processor.background_tasks.clone(),
        );
        turn_processor.resume_durable_bug_dispatch();
        let thread_queue_processor = ThreadQueueRequestProcessor::new(
            state_db.clone(),
            &thread_processor,
            turn_processor.clone(),
        );
        thread_queue_processor.start_shared_revision_observer();
        thread_processor.thread_queue_processor = Some(thread_queue_processor.clone());
        if matches!(plugin_startup_tasks, crate::PluginStartupTasks::Start) {
            // Keep plugin startup warmups aligned at app-server startup.
            let on_effective_plugins_changed =
                plugin_processor.effective_plugins_changed_callback();
            thread_manager
                .plugins_manager()
                .maybe_start_plugin_startup_tasks_for_config(
                    &config.plugins_config_input(),
                    auth_manager,
                    config_manager.plugin_config_reload_for_cwd(config.cwd.clone()),
                    Some(on_effective_plugins_changed),
                );
        }
        let config_processor = ConfigRequestProcessor::new(
            outgoing.clone(),
            config_manager.clone(),
            thread_manager.clone(),
            analytics_events_client,
        );
        let environment_processor =
            EnvironmentRequestProcessor::new(thread_manager.environment_manager());
        let external_agent_config_processor = ExternalAgentConfigRequestProcessor::new(
            outgoing.clone(),
            config_processor.clone(),
            state_db,
            config.codex_home.to_path_buf(),
            thread_processor.background_tasks.clone(),
            bug_worker_shutdown.clone(),
            config_manager.clone(),
            Arc::clone(&thread_manager),
            Arc::clone(&thread_store),
        );
        let fs_processor = FsRequestProcessor::new(
            Arc::clone(&environment_manager_for_requests),
            FsWatchManager::new(outgoing.clone()),
        );
        let windows_sandbox_processor = WindowsSandboxRequestProcessor::new(
            outgoing.clone(),
            Arc::clone(&config),
            config_manager,
        );

        Self {
            outgoing,
            draining: AtomicBool::new(false),
            models_refresh_worker,
            skills_watcher,
            account_processor,
            apps_processor,
            catalog_processor,
            command_exec_processor,
            process_exec_processor,
            config_processor,
            environment_processor,
            external_agent_config_processor,
            feedback_processor,
            fs_processor,
            initialize_processor,
            marketplace_processor,
            mcp_processor,
            plugin_processor,
            project_processor,
            remote_control_processor,
            search_processor,
            thread_processor,
            thread_manager,
            turn_processor,
            thread_queue_processor,
            bug_worker_shutdown,
            windows_sandbox_processor,
            request_serialization_queues: RequestSerializationQueues::default(),
            _managed_root_admission_reclaimer: managed_root_admission_reclaimer,
        }
    }

    pub async fn clear_runtime_references(&self) {
        self.account_processor.clear_external_auth().await;
        self.apps_processor.shutdown();
        self.models_refresh_worker.shutdown();
        self.skills_watcher.shutdown();
    }

    pub fn begin_drain(&self) {
        self.draining
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Freeze server-request issuance while standalone cleanup receives replies.
    pub fn stop_server_request_publication(&self) {
        self.outgoing.stop_server_request_publication();
    }

    pub async fn process_request(
        self: &Arc<Self>,
        connection_id: ConnectionId,
        mut request: JSONRPCRequest,
        transport: &AppServerTransport,
        session: Arc<ConnectionSessionState>,
    ) {
        let request_method = request.method.as_str();
        // Only the transport owner can establish a remote-control connection.
        // Never infer phone provenance from a self-reported client name.
        let remote_observation = codex_protocol::timing::observations::enabled()
            && self.outgoing.connection_is_remote_control(connection_id).await;
        let local_observation = codex_protocol::timing::observations::enabled()
            && matches!(transport, AppServerTransport::Stdio)
            && matches!(
                request_method,
                "thread/list"
                    | "thread/read"
                    | "thread/resume"
                    | "thread/turns/list"
                    | "thread/items/list"
                    | "thread/queue/list"
                    | "thread/queue/add"
                    | "thread/metadata/update"
                    | "turn/start"
                    | "config/read"
                    | "hooks/list"
                    | "fs/getMetadata"
            );
        let mobile_observation_id = if remote_observation || local_observation {
            let operation = if remote_observation {
                uuid::Uuid::now_v7().to_string()
            } else {
                format!("local:{}", uuid::Uuid::now_v7())
            };
            let method = ClientRequest::canonical_method_name(request_method).unwrap_or("other");
            let _ = codex_protocol::timing::observations::record(
                if remote_observation { "mobile_rpc_received" } else { "local_rpc_received" }, "", "", &operation,
                serde_json::json!({"schema_version":1, "connection_id":connection_id.0,
                    "method":method, "boundary":if remote_observation { "remote_control_server_ingress_not_phone_tap" } else { "local_server_ingress" },
                    "request_key_sha256":codex_app_server_transport::rpc_request_key_v1(&request.id),
                    "request_key_version":1,
                    "file_path_facts":(remote_observation && request_method == "fs/readFile").then(|| {
                        let params = request.params.as_ref();
                        let path = params.and_then(|params| params.get("path"));
                        let mut facts = FsRequestProcessor::file_path_facts(
                            path.and_then(serde_json::Value::as_str));
                        facts["params_is_object"] = serde_json::json!(params.is_some_and(serde_json::Value::is_object));
                        facts["path_present"] = serde_json::json!(path.is_some());
                        facts["path_is_absolute"] = serde_json::json!(path.and_then(serde_json::Value::as_str)
                            .map(|path| std::path::Path::new(path).is_absolute()));
                        facts
                    }),
                    "directory_path_facts":(remote_observation && request_method == "fs/readDirectory").then(|| {
                        FsRequestProcessor::directory_path_facts(request.params.as_ref()
                            .and_then(|params| params.get("path"))
                            .and_then(serde_json::Value::as_str))
                    })}),
            );
            Some(operation)
        } else {
            None
        };
        // The typed work budget runs only after decoding. Bound every raw
        // envelope, including unknown methods and invalid parameters, before
        // copying request IDs or trace data into a registered context.
        let control_envelope = request_method == "initialize"
            || codex_app_server_protocol_types::client_request_is_control(request_method);
        let request_limit = if control_envelope {
            MAX_CONTROL_REQUEST_BYTES
        } else {
            MAX_ORDINARY_REQUEST_BYTES
        };
        let raw_bytes = serialized_request_bytes_up_to(&request, request_limit);
        if raw_bytes > request_limit {
            if let Some(operation) = mobile_observation_id.as_deref() {
                let _ = codex_protocol::timing::observations::record(
                    if operation.starts_with("local:") { "local_rpc_rejected" } else { "mobile_rpc_rejected" }, "", "", operation,
                    serde_json::json!({"reason":if control_envelope {
                        "control_envelope_too_large"
                    } else {
                        "request_envelope_too_large"
                    }}),
                );
            }
            let JSONRPCRequest { id, method, params, trace } = request;
            drop((method, params, trace));
            self.reject_raw_envelope(
                ConnectionRequestId { connection_id, request_id: id },
                invalid_request(if control_envelope {
                    "control envelope exceeds the 64 KiB limit; request not admitted"
                } else {
                    "request exceeds the 16 MiB limit"
                }),
            ).await;
            return;
        }
        // Observed methods outside the allowlist are recorded as "other", which
        // cannot name an API this server lacks. Retain only a protocol identifier.
        let unimplemented_method = mobile_observation_id.as_ref().and_then(|_| {
            (request_method.len() <= 64
                && request_method.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'_' | b'-')
                }))
                .then(|| request_method.to_owned())
        });
        let needs_compact_rejection = raw_bytes > MAX_RAW_REJECTION_METADATA_BYTES
            && serialized_request_bytes_up_to(
                &(&request.method, &request.id, &request.trace),
                MAX_RAW_REJECTION_METADATA_BYTES,
            ) > MAX_RAW_REJECTION_METADATA_BYTES;
        let (early_decoded, early_observation) = if needs_compact_rejection {
            // The raw envelope is already bounded. Decode without creating a
            // span or cloning the trace carrier: failed requests can retain
            // only the compact rejection ID, even in tracing exporters.
            let observation = mobile_observation_id.as_deref().map(start_raw_request_admission);
            let decoded = if ClientRequest::canonical_method_name(request_method).is_some() {
                // A registered method is small and may be an alias. Keep its
                // original spelling and trace for the accepted request's span.
                deserialize_client_request(JSONRPCRequest {
                    id: request.id.clone(),
                    method: request.method.clone(),
                    params: request.params.take(),
                    trace: None,
                })
            } else {
                Err(unknown_client_request(request_method))
            };
            match decoded {
                Ok(decoded) => (Some(decoded), observation),
                Err(error) => {
                    finish_raw_request_admission(observation, Err(&error), unimplemented_method);
                    let JSONRPCRequest { id, method, params, trace } = request;
                    drop((method, params, trace));
                    self.reject_raw_envelope(
                        ConnectionRequestId { connection_id, request_id: id },
                        error,
                    ).await;
                    return;
                }
            }
        } else {
            (None, None)
        };
        tracing::trace!(
            ?connection_id,
            request_id = ?request.id,
            rpc.request_key_sha256_v1 = %codex_app_server_transport::rpc_request_key_v1(&request.id),
            rpc.clock_id = codex_protocol::timing::process_clock_domain_id(),
            rpc.operation_id = mobile_observation_id.as_deref().unwrap_or_default(),
            rpc.method_category = ClientRequest::canonical_method_name(request_method).unwrap_or("other"),
            "app-server request: {request_method}"
        );
        let request_id = ConnectionRequestId {
            connection_id,
            request_id: request.id.clone(),
        };
        let request_span =
            crate::app_server_tracing::request_span(&request, transport, connection_id, &session);
        if let Some(operation) = mobile_observation_id.as_deref() {
            request_span.record("rpc.operation_id", operation);
        }
        let request_trace = request.trace.take().map(|trace| W3cTraceContext {
            traceparent: trace.traceparent,
            tracestate: trace.tracestate,
        });
        let mut request_context = RequestContext::new(request_id.clone(), request_span, request_trace);
        request_context.set_mobile_observation_id(mobile_observation_id);
        Self::run_request_with_context(
            Arc::clone(&self.outgoing),
            request_context.clone(),
            async {
                let observation = early_observation.or_else(|| {
                    request_context.mobile_observation_id().map(start_raw_request_admission)
                });
                let decoded = match early_decoded {
                    Some(request) => Ok(request),
                    None => deserialize_client_request(request),
                };
                let result = match decoded {
                    Ok(codex_request) => {
                        // Websocket callers finalize outbound readiness in lib.rs after mirroring
                        // session state into outbound state and sending initialize notifications to
                        // this specific connection. Passing `None` avoids marking the connection
                        // ready too early from inside the shared request handler.
                        self.handle_client_request(
                            request_id.clone(),
                            codex_request,
                            Arc::clone(&session),
                            /*outbound_initialized*/ None,
                            request_context.clone(),
                        )
                        .await
                    }
                    Err(error) => Err(error),
                };
                finish_raw_request_admission(
                    observation,
                    result.as_ref().map(|()| ()),
                    unimplemented_method,
                );
                if let Err(error) = result {
                    self.outgoing.queue_error(request_id.clone(), error).await;
                }
            },
        )
        .await;
    }

    async fn reject_raw_envelope(&self, request_id: ConnectionRequestId, error: JSONRPCErrorError) {
        if serialized_request_bytes_up_to(&request_id.request_id, MAX_RAW_REJECTION_METADATA_BYTES)
            > MAX_RAW_REJECTION_METADATA_BYTES
        {
            // As in transport-level rejection, an oversized identity is not
            // safe to echo. Retire the route rather than alter or truncate it.
            self.outgoing.fail_connection_delivery(request_id.connection_id).await;
        } else {
            // The RPC owner fences duplicates and bounds the rejection tasks.
            self.outgoing.send_unregistered_error(request_id, error).await;
        }
    }

    /// Handles a typed request path used by in-process embedders.
    ///
    /// This bypasses JSON request deserialization but keeps identical request
    /// semantics by delegating to `handle_client_request`.
    pub async fn process_client_request(
        self: &Arc<Self>,
        connection_id: ConnectionId,
        request: ClientRequest,
        session: Arc<ConnectionSessionState>,
        outbound_initialized: &AtomicBool,
        parent_trace: Option<codex_protocol::protocol::W3cTraceContext>,
    ) {
        if (request.is_control() || matches!(&request, ClientRequest::Initialize { .. }))
            && serialized_request_bytes_up_to(&(&request, &parent_trace), 64 * 1024) > 64 * 1024
        {
            self.outgoing
                .send_unregistered_error(
                    ConnectionRequestId {
                        connection_id,
                        request_id: request.id().clone(),
                    },
                    invalid_request("control envelope exceeds the 64 KiB limit; request not admitted"),
                )
                .await;
            return;
        }
        let request_id = ConnectionRequestId {
            connection_id,
            request_id: request.id().clone(),
        };
        let request_span = crate::app_server_tracing::typed_request_span(
            &request,
            connection_id,
            &session,
            parent_trace.as_ref(),
        );
        let request_context = RequestContext::new(request_id.clone(), request_span, parent_trace);
        tracing::trace!(
            ?connection_id,
            request_id = ?request_id.request_id,
            "app-server typed request"
        );
        Self::run_request_with_context(
            Arc::clone(&self.outgoing),
            request_context.clone(),
            async {
                // In-process clients do not have the websocket transport loop that performs
                // post-initialize bookkeeping, so they still finalize outbound readiness in
                // the shared request handler.
                let result = self
                    .handle_client_request(
                        request_id.clone(),
                        request,
                        Arc::clone(&session),
                        Some(outbound_initialized),
                        request_context.clone(),
                    )
                    .await;
                if let Err(error) = result {
                    self.outgoing.queue_error(request_id.clone(), error).await;
                }
            },
        )
        .await;
    }

    pub async fn process_notification(
        &self,
        connection_id: ConnectionId,
        notification: JSONRPCNotification,
    ) {
        let metadata = notification_log_metadata(connection_id, &notification);
        tracing::info!(
            connection_id = ?metadata.connection_id,
            method = metadata.method,
            method_truncated = metadata.method_truncated,
            params_present = metadata.params_present,
            "<- notification"
        );
    }

    /// Handles typed notifications from in-process clients.
    pub async fn process_client_notification(&self, notification: ClientNotification) {
        // Currently, we do not expect to receive any typed notifications from
        // in-process clients, so we just log them.
        tracing::info!("<- typed notification: {:?}", notification);
    }

    async fn run_request_with_context<F>(
        outgoing: Arc<OutgoingMessageSender>,
        request_context: RequestContext,
        request_fut: F,
    ) where
        F: Future<Output = ()>,
    {
        if !outgoing
            .register_request_context(request_context.clone())
            .await
        {
            // A same-ID rejection would be indistinguishable from the first
            // operation's terminal. Retire delivery; accepted thread work keeps
            // its own owner and may still need outcome recovery.
            outgoing
                .fail_connection_delivery(request_context.request_id().connection_id)
                .await;
            return;
        }
        request_fut.instrument(request_context.span()).await;
    }

    pub async fn drain_background_tasks(&self) {
        self.bug_worker_shutdown.cancel();
        self.models_refresh_worker.shutdown_and_wait().await;
        self.thread_processor.drain_background_tasks().await;
    }

    /// Call only after ingress and terminal producers have stopped. Writers
    /// must remain alive until these physical delivery receipts settle.
    pub async fn finish_shutdown_delivery(&self) {
        tokio::join!(
            self.command_exec_processor.drain_run_tasks(),
            self.process_exec_processor.drain_run_tasks(),
        );
        self.outgoing.settle_delivery_tasks().await;
    }

    pub async fn connection_closed(
        &self,
        connection_id: ConnectionId,
        session_state: &ConnectionSessionState,
    ) {
        session_state.rpc_gate.close().await;
        // Retained RPCs can be waiting on a server request addressed to this
        // peer (for example, required MCP startup). Retire that authority
        // before waiting for those RPCs to settle.
        self.outgoing.retire_connection_callbacks(connection_id).await;
        self.request_serialization_queues
            .cancel_for_gate(&session_state.rpc_gate)
            .await;
        let aborted_rpc_tasks = session_state.rpc_gate.shutdown().await;
        if aborted_rpc_tasks > 0 {
            tracing::warn!(
                ?connection_id,
                aborted_rpc_tasks,
                "aborted connection RPCs that did not stop during shutdown grace period"
            );
        }
        self.outgoing.finish_connection_closed(connection_id).await;
        self.fs_processor.connection_closed(connection_id).await;
        self.search_processor.connection_closed(connection_id).await;
        self.command_exec_processor
            .connection_closed(connection_id)
            .await;
        self.process_exec_processor
            .connection_closed(connection_id)
            .await;
        self.thread_processor.connection_closed(connection_id).await;
    }

    /// Handle a standalone JSON-RPC response originating from the peer.
    pub async fn process_response(
        &self,
        connection_id: ConnectionId,
        response: JSONRPCResponse,
    ) {
        let JSONRPCResponse { id, result, .. } = response;
        tracing::info!(?connection_id, ?id, "<- response");
        self.outgoing
            .notify_client_response(connection_id, id, result)
            .await
    }

    /// Handle an error object received from the peer.
    pub async fn process_error(&self, connection_id: ConnectionId, err: JSONRPCError) {
        tracing::error!(
            ?connection_id,
            request_id = ?err.id,
            code = ?err.error.code,
            "<- error"
        );
        self.outgoing
            .notify_client_error(connection_id, err.id, err.error)
            .await;
    }

    async fn handle_client_request(
        self: &Arc<Self>,
        connection_request_id: ConnectionRequestId,
        codex_request: ClientRequest,
        session: Arc<ConnectionSessionState>,
        // `Some(...)` means the caller wants initialize to immediately mark the
        // connection outbound-ready. Websocket JSON-RPC calls pass `None` so
        // lib.rs can deliver connection-scoped initialize notifications first.
        outbound_initialized: Option<&AtomicBool>,
        mut request_context: RequestContext,
    ) -> Result<(), JSONRPCErrorError> {
        let connection_id = connection_request_id.connection_id;
        if matches!(&codex_request, ClientRequest::Initialize { .. }) {
            let bytes = serialized_request_bytes_up_to(&codex_request, 64 * 1024);
            let bytes = bytes.saturating_add(request_context.retained_trace_bytes_up_to(
                (64_usize * 1024).saturating_sub(bytes)));
            if bytes > 64 * 1024 {
                return Err(invalid_request("initialize exceeds the 64 KiB limit"));
            }
            if !self.outgoing.admit_request_work(&mut request_context, bytes, false).await {
                return Err(overloaded_error(OverloadReason::SerializedRequestQueue,
                    "initialize outstanding request budget exhausted"));
            }
        }
        if let ClientRequest::Initialize { request_id, params } = codex_request {
            let connection_initialized = self
                .initialize_processor
                .initialize(
                    connection_id,
                    request_id,
                    params,
                    &session,
                    outbound_initialized,
                )
                .await?;
            if connection_initialized {
                self.thread_processor
                    .thread_state_manager
                    .connection_initialized(
                        connection_id,
                        ConnectionCapabilities {
                            request_attestation: session.request_attestation(),
                            experimental_api: session.experimental_api_enabled(),
                        },
                        &session.rpc_gate,
                        || {
                            if let Some(ready) = outbound_initialized {
                                ready.store(true, std::sync::atomic::Ordering::Release);
                            }
                        },
                    )
                    .await;
            }
            return Ok(());
        }

        self.dispatch_initialized_client_request(
            connection_request_id,
            codex_request,
            session,
            request_context,
        )
        .await
    }

    async fn dispatch_initialized_client_request(
        self: &Arc<Self>,
        connection_request_id: ConnectionRequestId,
        codex_request: ClientRequest,
        session: Arc<ConnectionSessionState>,
        mut request_context: RequestContext,
    ) -> Result<(), JSONRPCErrorError> {
        if !session.initialized() {
            return Err(invalid_request("Not initialized"));
        }
        if self.draining.load(std::sync::atomic::Ordering::Acquire)
            && matches!(
                &codex_request,
                ClientRequest::TurnStart { .. }
                    | ClientRequest::ThreadCompactStart { .. }
                    | ClientRequest::ThreadStart { .. }
                    | ClientRequest::ThreadResume { .. }
                    | ClientRequest::ThreadFork { .. }
                    | ClientRequest::ThreadQueueStart { .. }
                    | ClientRequest::ThreadQueueAdd { .. }
                    | ClientRequest::ThreadShellCommand { .. }
            )
        {
            return Err(JSONRPCErrorError {
                code: -32000,
                message: "app-server is draining; retry new work after reconnecting".into(),
                data: Some(serde_json::json!({"kind": "server_draining", "retryable": true})),
            });
        }

        if let Some(reason) = codex_request.experimental_reason()
            && !session.experimental_api_enabled()
        {
            return Err(invalid_request(experimental_required_message(reason)));
        }
        let control = codex_request.is_control();
        let steering = matches!(&codex_request, ClientRequest::TurnSteer { .. });
        let max_request_bytes = MAX_ORDINARY_REQUEST_BYTES;
        let estimated_request_bytes = serialized_request_bytes_up_to(
            &(&codex_request, &connection_request_id.request_id),
            max_request_bytes,
        );
        let estimated_request_bytes = estimated_request_bytes.saturating_add(
            request_context.retained_trace_bytes_up_to(
                max_request_bytes.saturating_sub(estimated_request_bytes),
            ),
        );
        // Capacity released by other work cannot make an individually oversized
        // request fit. Report that separately from temporary admission pressure.
        let request_byte_limit = if control { MAX_CONTROL_REQUEST_BYTES } else { max_request_bytes };
        let request_too_large = estimated_request_bytes > request_byte_limit;
        if request_too_large
            || !self
                .outgoing
                .admit_request_work(&mut request_context, estimated_request_bytes, control)
                .await
        {
            self.initialize_processor.track_initialized_request(
                connection_request_id.connection_id,
                connection_request_id.request_id.clone(),
                &codex_request,
            );
            self.initialize_processor.track_initialized_request_error(
                connection_request_id.connection_id,
                connection_request_id.request_id.clone(),
            );
            if request_too_large {
                return Err(invalid_request(if control {
                    "control request exceeds the 64 KiB limit"
                } else {
                    "request exceeds the 16 MiB limit"
                }));
            }
            return Err(overloaded_error(
                OverloadReason::SerializedRequestQueue,
                "outstanding request budget exhausted; wait for accepted requests to finish",
            ));
        }
        let connection_id = connection_request_id.connection_id;
        self.initialize_processor.track_initialized_request(
            connection_id,
            connection_request_id.request_id.clone(),
            &codex_request,
        );

        let serialization_scope = codex_request.serialization_scope();
        let preparation_gate = Arc::clone(&session.rpc_gate);
        let error_id = connection_request_id.request_id.clone();
        // Capture the generation before the request can wait in preparation.
        // A control-lane startup interrupt revokes every earlier queued start.
        let turn_start_cancellation = match &codex_request {
            ClientRequest::TurnStart { params, .. } => {
                Some(self.turn_processor.turn_start_cancellation(&params.thread_id).await?)
            }
            ClientRequest::ThreadQueueStart { params, .. } => {
                Some(self.turn_processor.turn_start_cancellation(&params.thread_id).await?)
            }
            _ => None,
        };
        let thread_state_manager = &self.thread_processor.thread_state_manager;
        let direct_turn_start = match &codex_request {
            ClientRequest::TurnStart { params, .. } => {
                let thread_id = ThreadId::from_string(&params.thread_id)
                    .map_err(|error| invalid_request(format!("invalid thread ID: {error}")))?;
                Some(thread_state_manager.register_direct_turn_start(
                    connection_request_id.clone(),
                    thread_id,
                ))
            }
            _ => None,
        };
        let direct_turn_start_cancel = match &codex_request {
            ClientRequest::TurnStartCancel { params, .. } => {
                ThreadId::from_string(&params.thread_id).ok().and_then(|thread_id| {
                    thread_state_manager.bind_direct_turn_start_cancellation(
                        &ConnectionRequestId {
                            connection_id,
                            request_id: params.request_id.clone(),
                        },
                        thread_id,
                    )
                })
            },
            _ => None,
        };
        let resume_thread_id = match &codex_request {
            ClientRequest::ThreadResume { params, .. } => {
                ThreadId::from_string(&params.thread_id).ok()
            }
            _ => None,
        };
        let client_metadata = InitializedClientMetadata {
            app_server_client_name: session.app_server_client_name().map(str::to_string),
            client_version: session.client_version().map(str::to_string),
            supports_openai_form_elicitation: session.supports_openai_form_elicitation(),
            rpc_gate: Arc::clone(&session.rpc_gate),
            turn_start_cancellation,
            direct_turn_start,
            direct_turn_start_cancel,
            mobile_observation_id: request_context.mobile_observation_id().map(str::to_string),
            prepared_thread_id: None,
        };
        let admission_error_request_id = connection_request_id.request_id.clone();
        let error_request_id = connection_request_id.clone();
        let rpc_gate = Arc::clone(&session.rpc_gate);
        let rpc_cancellation = rpc_gate.cancellation_token();
        let handler_rpc_gate = Arc::clone(&rpc_gate);
        let retain_settlement = request_retains_settlement(&codex_request);
        let processor = Arc::clone(self);
        let span = request_context.span();
        let queue_observation = request_context.mobile_observation_id().map(|operation| {
            codex_protocol::timing::observations::Span::start(
                "rpc_queued", "", "", operation, serde_json::Value::Null)
        });
        let make_request = move |prepared_thread_id| QueuedInitializedRequest::new_with_estimated_bytes(
            rpc_gate,
            estimated_request_bytes,
            async move {
                if rpc_cancellation.is_cancelled() { return; }
                if let Some(observation) = queue_observation {
                    observation.finish("started", serde_json::Value::Null);
                }
                let processor_for_request = Arc::clone(&processor);
                if let Some(result) = observe_request_until_disconnect(
                    &rpc_cancellation,
                    retain_settlement,
                    AssertUnwindSafe(processor_for_request.handle_initialized_client_request(
                        connection_request_id,
                        codex_request,
                        request_context,
                        InitializedClientMetadata {
                            rpc_gate: handler_rpc_gate,
                            prepared_thread_id,
                            ..client_metadata
                        },
                    ))
                    .catch_unwind(),
                ).await {
                    match result {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => {
                            processor.outgoing.send_error(error_request_id, error).await;
                        }
                        Err(_) => {
                            processor.outgoing.send_error(
                                error_request_id,
                                internal_error("initialized request handler panicked"),
                            ).await;
                        }
                    }
                }
            }
            .instrument(span),
        ).retain_settlement(retain_settlement);

        if let Some(scope) = serialization_scope {
            // A loaded explicit resume ID already owns the handler's live path.
            // Probe without waiting on the thread map: a cold or contended
            // lookup must keep its ordered path ticket and resolve as before.
            let (scope, prepared_thread_id) = if !control
                && !steering
                && matches!(&scope, ClientRequestSerializationScope::ThreadPath { .. })
                && let Some(thread_id) = resume_thread_id
                && self
                    .thread_manager
                    .get_thread(thread_id)
                    .now_or_never()
                    .is_some_and(|result| result.is_ok())
            {
                (
                    ClientRequestSerializationScope::Thread { thread_id: thread_id.to_string() },
                    Some(thread_id),
                )
            } else {
                (scope, None)
            };
            if !control
                && !steering
                && matches!(&scope, ClientRequestSerializationScope::Thread { .. })
            {
                let (key, access) = RequestSerializationQueueKey::try_from_scope(connection_id, scope)
                    .await
                    .map_err(|error| invalid_request(format!(
                        "thread request preparation failed before dispatch: {error}"
                    )))?;
                let processor = Arc::clone(self);
                let deferred_key = key.clone();
                let deferred_error_id = admission_error_request_id.clone();
                let admission = self
                    .request_serialization_queues
                    .enqueue_known_thread(key, make_request(prepared_thread_id), move |request| {
                        QueuedInitializedRequest::new_with_estimated_bytes(
                            preparation_gate,
                            estimated_request_bytes,
                            async move {
                                processor.publish_prepared_request(
                                    deferred_key,
                                    access,
                                    request,
                                    ConnectionRequestId {
                                        connection_id,
                                        request_id: deferred_error_id,
                                    },
                                ).await;
                            },
                        )
                    })
                    .await;
                if matches!(admission, RequestAdmission::Rejected(_)) {
                    self.initialize_processor.track_initialized_request_error(
                        connection_id,
                        admission_error_request_id,
                    );
                    return Err(serialized_request_queue_overloaded());
                }
                return Ok(());
            }

            let path_preparation = matches!(&scope, ClientRequestSerializationScope::ThreadPath { .. });
            let identity_ticket = ThreadPreparationIdentity::default();
            let preparation_processor = Arc::clone(self);
            let preparation_rejected_request_id = admission_error_request_id.clone();
            let preparation_cancellation = preparation_gate.cancellation_token();
            // The path may alias any thread. Resolve path tickets concurrently,
            // publish them in arrival order, and release a cancelled ticket
            // without waiting for the bounded store worker to finish.
            let resolution = match scope {
                ClientRequestSerializationScope::ThreadPath { path } => {
                    let processor = Arc::clone(self);
                    let deadline = tokio::time::Instant::now() + THREAD_PATH_PREPARATION_DEADLINE;
                    let identity = identity_ticket.clone();
                    let resolver = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                        let resolution = tokio::time::timeout_at(deadline, async {
                            // A loaded explicit resume ID already determines the
                            // queue key. Probe before entering the bounded I/O
                            // pool; the handler still validates path and identity.
                            if let Some(thread_id) = resume_thread_id
                                && processor.thread_manager.get_thread(thread_id).await.is_ok()
                            {
                                return Ok(thread_id);
                            }
                            processor.thread_processor.prepare_thread_path_identity(
                                path,
                                resume_thread_id,
                            ).await
                        }).await;
                        let resolution = match resolution {
                            Ok(result) if tokio::time::Instant::now() < deadline => result,
                            _ => Err(invalid_request(
                                "thread path preparation timed out; request not dispatched",
                            )),
                        };
                        identity.settle(resolution.as_ref().ok().map(ToString::to_string));
                        resolution
                    }));
                    futures::future::Either::Left(async move {
                        let thread_id = resolver.await.map_err(|error| {
                            internal_error(format!("thread request preparation failed: {error}"))
                        })??;
                        Ok((
                            RequestSerializationQueueKey::Thread { thread_id: thread_id.to_string() },
                            RequestSerializationAccess::Exclusive,
                            Some(thread_id),
                        ))
                    })
                }
                scope => futures::future::Either::Right(async move {
                    RequestSerializationQueueKey::try_from_scope(connection_id, scope)
                        .await
                        .map(|(key, access)| (key, access, None))
                        .map_err(|error| invalid_request(format!(
                            "thread request preparation failed before dispatch: {error}"
                        )))
                }),
            };
            let prepare = async move {
                let result = tokio::select! {
                    biased;
                    _ = preparation_cancellation.cancelled() => return,
                    result = resolution => result,
                };
                let (key, access, prepared_thread_id) = match result {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        preparation_processor
                            .initialize_processor
                            .track_initialized_request_error(
                                connection_id,
                                admission_error_request_id,
                            );
                        preparation_processor
                            .outgoing
                            .queue_error(
                                ConnectionRequestId {
                                    connection_id,
                                    request_id: error_id,
                                },
                                error,
                            )
                            .await;
                        return;
                    }
                };
                // Steering targets an already active turn and validates its ID
                // in core. It must not wait for an unrelated thread mutation or
                // an unresolved path ticket, but still keeps bounded payloads.
                let key = if steering {
                    RequestSerializationQueueKey::Steering(Box::new(key))
                } else {
                    key
                };
                let access = if control && access == RequestSerializationAccess::Exclusive {
                    RequestSerializationAccess::OrderedControl
                } else {
                    access
                };
                preparation_processor.publish_prepared_request(
                    key,
                    access,
                    make_request(prepared_thread_id),
                    ConnectionRequestId { connection_id, request_id: error_id },
                ).await;
            };
            if path_preparation {
                let prepare = QueuedInitializedRequest::new_with_estimated_bytes(
                    preparation_gate,
                    estimated_request_bytes,
                    prepare,
                ).with_preparation_identity(identity_ticket);
                if matches!(
                    self.request_serialization_queues
                        .enqueue_thread_path_preparation(prepare)
                        .await,
                    RequestAdmission::Rejected(_)
                ) {
                    self.initialize_processor.track_initialized_request_error(
                        connection_id,
                        preparation_rejected_request_id,
                    );
                    return Err(serialized_request_queue_overloaded());
                }
            } else {
                prepare.await;
            }
        } else {
            tokio::spawn(async move {
                make_request(None).run().await;
            });
        }
        Ok(())
    }

    async fn publish_prepared_request(
        self: &Arc<Self>,
        key: RequestSerializationQueueKey,
        access: RequestSerializationAccess,
        request: QueuedInitializedRequest,
        request_id: ConnectionRequestId,
    ) {
        if matches!(
            self.request_serialization_queues.enqueue(key, access, request).await,
            RequestAdmission::Rejected(_)
        ) {
            self.initialize_processor.track_initialized_request_error(
                request_id.connection_id,
                request_id.request_id.clone(),
            );
            self.outgoing.queue_error(request_id, serialized_request_queue_overloaded()).await;
        }
    }

    // Keep handler state out of the cancellation/select wrapper's stack frame.
    // The request still runs lazily in the same task, under its existing panic boundary.
    fn handle_initialized_client_request(
        self: Arc<Self>,
        connection_request_id: ConnectionRequestId,
        codex_request: ClientRequest,
        request_context: RequestContext,
        client_metadata: InitializedClientMetadata,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<(), JSONRPCErrorError>> + Send>>
    {
        Box::pin(async move {
            let InitializedClientMetadata {
                app_server_client_name,
                client_version,
                supports_openai_form_elicitation,
                rpc_gate,
                turn_start_cancellation,
                direct_turn_start,
                direct_turn_start_cancel,
                mobile_observation_id,
                prepared_thread_id,
            } = client_metadata;
            let connection_id = connection_request_id.connection_id;
            let request_id = ConnectionRequestId {
                connection_id,
                request_id: codex_request.id().clone(),
            };
            let observation = mobile_observation_id.as_deref().map(|operation| {
                codex_protocol::timing::observations::Span::start(
                    if operation.starts_with("local:") { "local_rpc_handler" } else { "mobile_rpc_handler" }, "", "", operation,
                    serde_json::json!({"method":codex_request.method_name(),
                        "connection_id":connection_id.0, "boundary":"initialized_handler"}),
                )
            });

            let result: Result<Option<ClientResponsePayload>, JSONRPCErrorError> =
                match codex_request {
                    ClientRequest::Initialize { .. } => {
                        panic!("Initialize should be handled before initialized request dispatch");
                    }
                    ClientRequest::ConfigRead { params, .. } => self
                        .config_processor
                        .read(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ExternalAgentConfigDetect { params, .. } => self
                        .external_agent_config_processor
                        .detect(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ExternalAgentConfigImport { params, .. } => self
                        .external_agent_config_processor
                        .import(request_id.clone(), params)
                        .await
                        .map(|()| None),
                    ClientRequest::ExternalAgentConfigImportHistoriesRead { .. } => self
                        .external_agent_config_processor
                        .read_import_histories()
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ExternalAgentConfigImportHistoriesList { params, .. } => self
                        .external_agent_config_processor
                        .list_import_histories(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ExternalAgentConfigImportHistoryRead { params, .. } => self
                        .external_agent_config_processor
                        .read_import_history(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::WindowsSandboxReadiness { .. } => self
                        .windows_sandbox_processor
                        .windows_sandbox_readiness()
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ConfigValueWrite { params, .. } => {
                        self.config_processor.value_write(params).await.map(Some)
                    }
                    ClientRequest::ConfigBatchWrite { params, .. } => {
                        self.config_processor.batch_write(params).await.map(Some)
                    }
                    ClientRequest::ExperimentalFeatureEnablementSet { params, .. } => {
                        self.config_processor
                            .experimental_feature_enablement_set(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::RemoteControlEnable { params, .. } => self
                        .remote_control_processor
                        .enable(
                            params.is_some_and(|params| params.ephemeral),
                            app_server_client_name.as_deref(),
                        )
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::RemoteControlDisable { params, .. } => self
                        .remote_control_processor
                        .disable(
                            params.is_some_and(|params| params.ephemeral),
                            app_server_client_name.as_deref(),
                            &request_id.request_id.to_string(),
                        )
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::RemoteControlStatusRead { .. } => self
                        .remote_control_processor
                        .status_read()
                        .map(|response| Some(response.into())),
                    ClientRequest::RemoteControlPairingStart { params, .. } => self
                        .remote_control_processor
                        .pairing_start(params, app_server_client_name.as_deref())
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::RemoteControlPairingStatus { params, .. } => self
                        .remote_control_processor
                        .pairing_status(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::RemoteControlClientsList { params, .. } => self
                        .remote_control_processor
                        .clients_list(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::RemoteControlClientsRevoke { params, .. } => self
                        .remote_control_processor
                        .clients_revoke(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ConfigRequirementsRead { .. } => self
                        .config_processor
                        .config_requirements_read()
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::EnvironmentInfo { params, .. } => {
                        self.environment_processor.environment_info(params).await
                    }
                    ClientRequest::FsReadFile { params, .. } => self
                        .fs_processor
                        .read_file(params, mobile_observation_id.as_deref())
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FsReadFileRange { params, .. } => self
                        .fs_processor
                        .read_file_range(params, mobile_observation_id.as_deref())
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FsWriteFile { params, .. } => self
                        .fs_processor
                        .write_file(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FsCreateDirectory { params, .. } => self
                        .fs_processor
                        .create_directory(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FsGetMetadata { params, .. } => self
                        .fs_processor
                        .get_metadata(params, mobile_observation_id.as_deref())
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FsReadDirectory { params, .. } => self
                        .fs_processor
                        .read_directory(params, mobile_observation_id.as_deref())
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FsRemove { params, .. } => self
                        .fs_processor
                        .remove(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FsCopy { params, .. } => self
                        .fs_processor
                        .copy(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FsWatch { params, .. } => self
                        .fs_processor
                        .watch(connection_id, params, &rpc_gate)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FsUnwatch { params, .. } => self
                        .fs_processor
                        .unwatch(connection_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ModelProviderCapabilitiesRead { .. } => self
                        .config_processor
                        .model_provider_capabilities_read()
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::GatewayOAuthRead { .. } => self
                        .config_processor
                        .gateway_oauth_read()
                        .await
                        .map(|response| Some(response.into())),
                    // Keep lifecycle-handler state out of the shared RPC poll frame.
                    ClientRequest::ThreadStart { params, .. } => {
                        Box::pin(self.thread_processor.thread_start(
                            request_id.clone(),
                            params,
                            app_server_client_name.clone(),
                            client_version.clone(),
                            supports_openai_form_elicitation,
                            request_context,
                        ))
                        .await
                        .map(|()| None)
                    }
                    ClientRequest::ThreadUnsubscribe { params, .. } => self
                        .thread_processor
                        .thread_unsubscribe(params, request_id.connection_id)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadResume { params, .. } => {
                        Box::pin(self.thread_processor.thread_resume(
                            request_id.clone(),
                            params,
                            app_server_client_name.clone(),
                            client_version.clone(),
                            /*supports_openai_form_elicitation*/
                            supports_openai_form_elicitation,
                            mobile_observation_id.as_deref(),
                            prepared_thread_id,
                        ))
                        .await
                        .map(|()| None)
                    }
                    ClientRequest::ThreadFork { params, .. } => {
                        Box::pin(self.thread_processor.thread_fork(
                            request_id.clone(),
                            params,
                            app_server_client_name.clone(),
                            client_version.clone(),
                            /*supports_openai_form_elicitation*/
                            supports_openai_form_elicitation,
                            prepared_thread_id,
                        ))
                        .await
                        .map(|()| None)
                    }
                    ClientRequest::ThreadArchive { params, .. } => {
                        self.thread_processor
                            .thread_archive(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::ThreadDelete { params, .. } => {
                        self.thread_processor
                            .thread_delete(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::ThreadIncrementElicitation { params, .. } => self
                        .thread_processor
                        .thread_increment_elicitation(&request_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadDecrementElicitation { params, .. } => self
                        .thread_processor
                        .thread_decrement_elicitation(&request_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadSetName { params, .. } => {
                        self.thread_processor
                            .thread_set_name(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::ThreadMetadataUpdate { params, .. } => self
                        .thread_processor
                        .thread_metadata_update(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadSettingsUpdate { params, .. } => self
                        .turn_processor
                        .thread_settings_update(&request_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadUnarchive { params, .. } => {
                        self.thread_processor
                            .thread_unarchive(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::ThreadCompactStart { params, .. } => self
                        .thread_processor
                        .thread_compact_start(&request_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadBackgroundTerminalsClean { params, .. } => self
                        .thread_processor
                        .thread_background_terminals_clean(&request_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadBackgroundTerminalsList { params, .. } => self
                        .thread_processor
                        .thread_background_terminals_list(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadBackgroundTerminalsTerminate { params, .. } => self
                        .thread_processor
                        .thread_background_terminals_terminate(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadRollback { params, .. } => {
                        self.thread_processor
                            .thread_rollback(&request_id, params, app_server_client_name.as_deref())
                            .await
                    }
                    ClientRequest::ThreadQueueList { params, .. } => self
                        .thread_queue_processor
                        .list(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadQueueAdd { params, .. } => self
                        .thread_queue_processor
                        .add(
                            params,
                            QueueOrigin {
                                request_id: request_id.clone(),
                                client_name: app_server_client_name.clone(),
                                client_version: client_version.clone(),
                                supports_openai_form_elicitation,
                            },
                        )
                        .await
                        .map(|()| None),
                    ClientRequest::ThreadQueueUpdate { params, .. } => self
                        .thread_queue_processor
                        .update(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadQueueReplace { params, .. } => self
                        .thread_queue_processor
                        .replace(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadQueueReplaceStatus { params, .. } => self
                        .thread_queue_processor
                        .replace_status(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadQueueDelete { params, .. } => self
                        .thread_queue_processor
                        .delete(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadQueueReorder { params, .. } => self
                        .thread_queue_processor
                        .reorder(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadQueueStart { params, .. } => self
                        .thread_queue_processor
                        .start(
                            params,
                            QueueOrigin {
                                request_id: request_id.clone(),
                                client_name: app_server_client_name.clone(),
                                client_version: client_version.clone(),
                                supports_openai_form_elicitation,
                            },
                            turn_start_cancellation,
                        )
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadList { params, .. } => self
                        .thread_processor
                        .thread_list(params, mobile_observation_id.as_deref())
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ProjectList { params, .. } => {
                        self.project_processor.project_list(params).await
                    }
                    ClientRequest::ProjectRead { params, .. } => {
                        self.project_processor.project_read(params).await
                    }
                    ClientRequest::ProjectCreate { params, .. } => {
                        self.project_processor.project_create(params).await
                    }
                    ClientRequest::ProjectImport { params, .. } => {
                        self.project_processor.project_import(params).await
                    }
                    ClientRequest::ProjectUpdate { params, .. } => {
                        self.project_processor.project_update(params).await
                    }
                    ClientRequest::ProjectMove { params, .. } => {
                        self.project_processor.project_move(params).await
                    }
                    ClientRequest::ProjectDelete { params, .. } => {
                        self.project_processor.project_delete(params).await
                    }
                    ClientRequest::ThreadSearch { params, .. } => self
                        .thread_processor
                        .thread_search(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadLoadedList { params, .. } => self
                        .thread_processor
                        .thread_loaded_list(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadRead { params, .. } => self
                        .thread_processor
                        .thread_read(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadCommandOutputRead { params, .. } => self
                        .thread_processor
                        .thread_command_output_read(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadTurnsList { params, .. } => self
                        .thread_processor
                        .thread_turns_list(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadItemsList { params, .. } => self
                        .thread_processor
                        .thread_items_list(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadShellCommand { params, .. } => self
                        .thread_processor
                        .thread_shell_command(&request_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::GetConversationSummary { params, .. } => self
                        .thread_processor
                        .conversation_summary(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::SkillsList { params, .. } => {
                        self.catalog_processor.skills_list(params).await
                    }
                    ClientRequest::SkillsExtraRootsSet { params, .. } => {
                        self.catalog_processor.skills_extra_roots_set(params).await
                    }
                    ClientRequest::HooksList { params, .. } => self
                        .catalog_processor
                        .hooks_list(params, mobile_observation_id.as_deref())
                        .await,
                    ClientRequest::MarketplaceAdd { params, .. } => {
                        self.marketplace_processor.marketplace_add(params, &rpc_gate).await
                    }
                    ClientRequest::MarketplaceRemove { params, .. } => {
                        self.marketplace_processor.marketplace_remove(params).await
                    }
                    ClientRequest::MarketplaceUpgrade { params, .. } => {
                        self.marketplace_processor.marketplace_upgrade(params).await
                    }
                    ClientRequest::PluginList { params, .. } => {
                        self.plugin_processor.plugin_list(params).await
                    }
                    ClientRequest::PluginInstalled { params, .. } => {
                        self.plugin_processor.plugin_installed(params).await
                    }
                    ClientRequest::PluginRead { params, .. } => {
                        self.plugin_processor.plugin_read(params).await
                    }
                    ClientRequest::PluginSkillRead { params, .. } => {
                        self.plugin_processor.plugin_skill_read(params).await
                    }
                    ClientRequest::PluginShareSave { params, .. } => {
                        self.plugin_processor.plugin_share_save(params).await
                    }
                    ClientRequest::PluginShareUpdateTargets { params, .. } => {
                        self.plugin_processor
                            .plugin_share_update_targets(params)
                            .await
                    }
                    ClientRequest::PluginShareList { params, .. } => {
                        self.plugin_processor.plugin_share_list(params).await
                    }
                    ClientRequest::PluginShareCheckout { params, .. } => {
                        self.plugin_processor.plugin_share_checkout(params).await
                    }
                    ClientRequest::PluginShareDelete { params, .. } => {
                        self.plugin_processor.plugin_share_delete(params).await
                    }
                    ClientRequest::AppsList { params, .. } => {
                        self.apps_processor.apps_list(&request_id, params).await
                    }
                    ClientRequest::AppsRead { params, .. } => {
                        self.apps_processor.apps_read(params).await
                    }
                    ClientRequest::AppsInstalled { params, .. } => self
                        .apps_processor
                        .apps_installed(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::SkillsConfigWrite { params, .. } => {
                        self.catalog_processor.skills_config_write(params).await
                    }
                    ClientRequest::PluginInstall { params, .. } => {
                        self.plugin_processor.plugin_install(params).await
                    }
                    ClientRequest::PluginUninstall { params, .. } => {
                        self.plugin_processor.plugin_uninstall(params).await
                    }
                    ClientRequest::ModelList { params, .. } => {
                        self.catalog_processor.model_list(params).await
                    }
                    ClientRequest::ExperimentalFeatureList { params, .. } => {
                        self.catalog_processor
                            .experimental_feature_list(params)
                            .await
                    }
                    ClientRequest::PermissionProfileList { params, .. } => {
                        self.catalog_processor.permission_profile_list(params).await
                    }
                    ClientRequest::CollaborationModeList { params, .. } => {
                        self.catalog_processor.collaboration_mode_list(params).await
                    }
                    ClientRequest::TurnStart { params, .. } => {
                        self.turn_processor
                            .turn_start(
                                request_id.clone(),
                                params,
                                app_server_client_name.clone(),
                                client_version.clone(),
                                /*supports_openai_form_elicitation*/
                                supports_openai_form_elicitation,
                                turn_start_cancellation,
                                direct_turn_start.ok_or_else(|| {
                                    internal_error("turn/start has no admission owner")
                                })?,
                            )
                            .await
                    }
                    ClientRequest::TurnStartCancel { .. } => {
                        let status = if direct_turn_start_cancel
                            .as_ref()
                            .is_some_and(DirectTurnStartCancellation::cancel)
                        {
                            TurnStartCancelStatus::Cancelled
                        } else {
                            TurnStartCancelStatus::NotMatched
                        };
                        Ok(Some(TurnStartCancelResponse { status }.into()))
                    }
                    ClientRequest::ThreadInjectItems { params, .. } => self
                        .turn_processor
                        .thread_inject_items(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::TurnSteer { params, .. } => {
                        self.thread_queue_processor.steer(&request_id, params).await
                    }
                    ClientRequest::TurnInterrupt { params, .. } => self
                        .turn_processor
                        .turn_interrupt(&request_id, params, &self.thread_queue_processor)
                        .await
                        .map(|response| response.map(Into::into)),
                    ClientRequest::BugCreate { params, .. } => {
                        self.turn_processor.bug_create(params).await
                    }
                    ClientRequest::McpServerOauthLogin { params, .. } => {
                        self.mcp_processor.mcp_server_oauth_login(params).await
                    }
                    ClientRequest::McpServerRefresh { .. } => {
                        self.mcp_processor.mcp_server_refresh().await
                    }
                    ClientRequest::McpServerStatusList { params, .. } => {
                        self.mcp_processor
                            .mcp_server_status_list(&request_id, params, rpc_gate.cancellation_token())
                            .await
                    }
                    ClientRequest::McpResourceRead { params, .. } => {
                        self.mcp_processor.mcp_resource_read(params).await
                    }
                    ClientRequest::McpServerToolCall { params, .. } => {
                        self.mcp_processor.mcp_server_tool_call(params).await
                    }
                    ClientRequest::WindowsSandboxSetupStart { params, .. } => {
                        self.windows_sandbox_processor
                            .windows_sandbox_setup_start(&request_id, params)
                            .await
                    }
                    ClientRequest::WindowsSandboxGrantReadRoot { params, .. } => self
                        .windows_sandbox_processor
                        .windows_sandbox_grant_read_root(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::LoginAccount { params, .. } => {
                        self.account_processor
                            .login_account(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::LogoutAccount { .. } => {
                        self.account_processor
                            .logout_account(request_id.clone())
                            .await
                    }
                    ClientRequest::CancelLoginAccount { params, .. } => {
                        self.account_processor.cancel_login_account(params).await
                    }
                    ClientRequest::GetAccount { params, .. } => {
                        self.account_processor.get_account(params).await
                    }
                    ClientRequest::GetAuthStatus { params, .. } => {
                        self.account_processor.get_auth_status(params).await
                    }
                    ClientRequest::GetAccountRateLimits { .. } => {
                        self.account_processor.get_account_rate_limits().await
                    }
                    ClientRequest::ConsumeAccountRateLimitResetCredit { params, .. } => {
                        self.account_processor
                            .consume_account_rate_limit_reset_credit(params)
                            .await
                    }
                    ClientRequest::GetAccountTokenUsage { .. } => {
                        self.account_processor.get_account_token_usage().await
                    }
                    ClientRequest::GetWorkspaceMessages { .. } => {
                        self.account_processor.get_workspace_messages().await
                    }
                    ClientRequest::SendAddCreditsNudgeEmail { params, .. } => {
                        self.account_processor
                            .send_add_credits_nudge_email(params)
                            .await
                    }
                    ClientRequest::GitDiffToRemote { params, .. } => {
                        git_diff_to_remote_response(params).await
                    }
                    ClientRequest::FuzzyFileSearch { params, .. } => self
                        .search_processor
                        .fuzzy_file_search(connection_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FuzzyFileSearchSessionStart { params, .. } => self
                        .search_processor
                        .fuzzy_file_search_session_start_response(connection_id, params, &rpc_gate)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FuzzyFileSearchSessionUpdate { params, .. } => self
                        .search_processor
                        .fuzzy_file_search_session_update_response(connection_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FuzzyFileSearchSessionStop { params, .. } => self
                        .search_processor
                        .fuzzy_file_search_session_stop(connection_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::OneOffCommandExec { params, .. } => {
                        self.command_exec_processor
                            .one_off_command_exec(&request_id, params, &rpc_gate)
                            .await
                    }
                    ClientRequest::CommandExecWrite { params, .. } => {
                        self.command_exec_processor
                            .command_exec_write(request_id.clone(), params, &rpc_gate)
                            .await
                    }
                    ClientRequest::CommandExecResize { params, .. } => {
                        self.command_exec_processor
                            .command_exec_resize(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::CommandExecTerminate { params, .. } => {
                        self.command_exec_processor
                            .command_exec_terminate(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::ProcessSpawn { params, .. } => self
                        .process_exec_processor
                        .process_spawn(request_id.clone(), params, &rpc_gate)
                        .await
                        .map(|()| None),
                    ClientRequest::ProcessWriteStdin { params, .. } => {
                        self.process_exec_processor
                            .process_write_stdin(request_id.clone(), params, &rpc_gate)
                            .await
                    }
                    ClientRequest::ProcessKill { params, .. } => {
                        self.process_exec_processor
                            .process_kill(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::ProcessResizePty { params, .. } => {
                        self.process_exec_processor
                            .process_resize_pty(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::FeedbackUpload { params, .. } => {
                        self.feedback_processor.feedback_upload(params).await
                    }
                };

            if let Some(observation) = observation {
                observation.finish(if result.is_ok() { "handler_returned" } else { "error" },
                    serde_json::json!({"error_code":result.as_ref().err().map(|error| error.code),
                        "inline_response_payload":matches!(&result, Ok(Some(_)))}));
            }
            let response_observation = mobile_observation_id.as_deref()
                .filter(|_| !matches!(&result, Ok(None)))
                .map(|operation| codex_protocol::timing::observations::Span::start(
                    if operation.starts_with("local:") { "local_rpc_response" } else { "mobile_rpc_response" }, "", "", operation,
                    serde_json::json!({"boundary":"response_owner_not_peer_receipt"})));
            match result {
                Ok(Some(response)) => {
                    self.outgoing
                        .send_response_as(request_id.clone(), response)
                        .await;
                }
                Ok(None) => {}
                Err(error) => {
                    self.outgoing.send_error(request_id.clone(), error).await;
                }
            }
            if let Some(observation) = response_observation {
                observation.finish("owner_returned_not_peer_receipt", serde_json::Value::Null);
            }
            Ok(())
        })
    }
}


