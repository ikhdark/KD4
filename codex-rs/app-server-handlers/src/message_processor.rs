//! Admission decodes requests; serialization schedules them by resource before dispatch.
//! Disconnect and shutdown stay here because they drain work across processors.

mod admission;
pub use admission::request_too_large;
mod dispatch;
mod removed_requests;
mod serialization;

use crate::connection_rpc_gate::ConnectionRpcGate;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::attestation::app_server_attestation_provider;
use crate::config_manager::ConfigManager;
use crate::extensions::thread_extensions;
use crate::fs_watch::FsWatchManager;
use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::OutgoingMessageSender;
use crate::outgoing_message::RequestContext;
use crate::request_processors::AccountRequestProcessor;
use crate::request_processors::AppsRequestProcessor;
use crate::request_processors::CatalogRequestProcessor;
use crate::request_processors::CommandExecRequestProcessor;
use crate::request_processors::ConfigRequestProcessor;
use crate::request_processors::FsRequestProcessor;
use crate::request_processors::InitializeRequestProcessor;
use crate::request_processors::MarketplaceRequestProcessor;
use crate::request_processors::McpRequestProcessor;
use crate::request_processors::PendingThreadUnloads;
use crate::request_processors::PluginRequestProcessor;
use crate::request_processors::ProcessExecRequestProcessor;
use crate::request_processors::ProjectRequestProcessor;
use crate::request_processors::RemoteControlRequestProcessor;
use crate::request_processors::SearchRequestProcessor;
use crate::request_processors::ThreadQueueRequestProcessor;
use crate::request_processors::ThreadRequestProcessor;
use crate::request_processors::TurnRequestProcessor;
use crate::request_serialization::RequestSerializationQueues;
use crate::thread_state::DirectTurnStartCancellation;
use crate::thread_state::DirectTurnStartRegistration;
use crate::thread_state::ThreadStateManager;
use crate::transport::RemoteControlHandle;
use codex_analytics::AnalyticsEventsClient;
use codex_analytics::AppServerRpcTransport;
use codex_app_server_protocol_types::ClientNotification;
use codex_app_server_protocol_types::ConfigWarningNotification;
use codex_app_server_protocol_types::JSONRPCError;
use codex_app_server_protocol_types::JSONRPCNotification;
use codex_app_server_protocol_types::JSONRPCResponse;
use codex_app_server_transport::MAX_CONTROL_REQUEST_BYTES;
use codex_chatgpt::workspace_settings;
use codex_core::ThreadManager;
use codex_core::config::Config;
use codex_exec_server::EnvironmentManager;
use codex_home::CodexHomeUserInstructionsProvider;
use codex_login::AuthManager;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SessionSource;
use codex_rollout::StateDbHandle;
use codex_state::log_db::LogDbLayer;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;

use crate::models_refresh_worker::ModelsRefreshWorker;

const LOGGED_NOTIFICATION_METHOD_BYTES: usize = 128;
const MAX_ORDINARY_REQUEST_BYTES: usize = 16 * 1024 * 1024;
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
        let end = notification
            .method
            .floor_char_boundary(LOGGED_NOTIFICATION_METHOD_BYTES);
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

pub struct MessageProcessor {
    draining: AtomicBool,
    outgoing: Arc<OutgoingMessageSender>,
    models_refresh_worker: ModelsRefreshWorker,
    _unreadable_rollout_notices: Option<AbortOnDropHandle<()>>,
    pub(crate) account_processor: AccountRequestProcessor,
    apps_processor: AppsRequestProcessor,
    catalog_processor: CatalogRequestProcessor,
    command_exec_processor: CommandExecRequestProcessor,
    process_exec_processor: ProcessExecRequestProcessor,
    config_processor: ConfigRequestProcessor,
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
    request_serialization_queues: RequestSerializationQueues,
    _managed_root_admission_reclaimer: codex_utils_pty::ManagedRootAdmissionReclaimerGuard,
}

use codex_app_server_rpc::connection_session::ConnectionSessionState;

pub struct MessageProcessorArgs {
    pub outgoing: Arc<OutgoingMessageSender>,
    pub analytics_events_client: AnalyticsEventsClient,
    pub config: Arc<Config>,
    pub config_manager: ConfigManager,
    pub environment_manager: Arc<EnvironmentManager>,
    pub log_db: Option<LogDbLayer>,
    pub state_db: Option<StateDbHandle>,
    /// What loading the configuration found at startup.
    pub config_warnings: Vec<ConfigWarningNotification>,
    /// What happened at startup and stays true for every client that connects later.
    pub startup_notices: Vec<ConfigWarningNotification>,
    pub session_source: SessionSource,
    pub auth_manager: Arc<AuthManager>,
    pub installation_id: String,
    pub rpc_transport: AppServerRpcTransport,
    pub remote_control_handle: Option<RemoteControlHandle>,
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
            .connection_initialized(connection_id, session, || {})
            .await;
    }

    /// Tell a client's new stream how the turns end that its old one followed.
    pub fn connection_replaced(&self, predecessor: ConnectionId, successor: ConnectionId) {
        let threads = self.thread_processor.thread_state_manager.clone();
        // A busy thread must not hold up the new stream's own requests.
        tokio::spawn(async move {
            threads.inherit_running_turn_ends(predecessor, successor).await;
        });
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


    /// Create a new `MessageProcessor`, retaining a handle to the outgoing
    /// `Sender` so handlers can enqueue messages to be written to stdout.
    pub fn new(args: MessageProcessorArgs) -> Self {
        let MessageProcessorArgs {
            outgoing,
            analytics_events_client,
            config,
            config_manager,
            environment_manager,
            log_db,
            state_db,
            config_warnings,
            startup_notices,
            session_source,
            auth_manager,
            installation_id,
            rpc_transport,
            remote_control_handle,
        } = args;
        let thread_state_manager = ThreadStateManager::new();
        // The thread store is intentionally process-scoped. Config reloads can
        // affect per-thread behavior, but they must not move newly started,
        // resumed, or forked threads to a different persistence backend/root.
        let thread_store = codex_core::local_thread_store(config.as_ref(), state_db.clone());
        let environment_manager_for_requests = Arc::clone(&environment_manager);
        let thread_manager = Arc::new({
            ThreadManager::new(
                config.as_ref(),
                auth_manager.clone(),
                session_source,
                environment_manager,
                thread_extensions(auth_manager.clone()),
                Arc::new(CodexHomeUserInstructionsProvider::new(
                    config.codex_home.clone(),
                )),
                Some(analytics_events_client.clone()),
                Arc::clone(&thread_store),
                state_db.clone(),
                installation_id,
                Some(app_server_attestation_provider(
                    outgoing.clone(),
                    thread_state_manager.clone(),
                )),
            )
        });
        let unreadable_rollout_notices = state_db.as_ref().map(|state_db| {
            crate::unreadable_rollout_notice::spawn(state_db.unreadable_rollouts(), outgoing.clone())
        });
        let models_manager = thread_manager.get_models_manager();
        let models_refresh_worker =
            crate::models_refresh_worker::spawn(&models_manager);
        thread_manager
            .plugins_manager()
            .set_analytics_events_client(analytics_events_client.clone());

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
        let plugin_processor = PluginRequestProcessor::new(
            auth_manager.clone(),
            Arc::clone(&thread_manager),
            analytics_events_client.clone(),
            config_manager.clone(),
            Arc::clone(&workspace_settings_cache),
            outgoing.clone(),
        );
        let plugins_changed = plugin_processor.effective_plugins_changed_callback();
        thread_manager.plugins_manager().set_workspace_policy({
            let config = Arc::clone(&config);
            let auth_manager = Arc::clone(&auth_manager);
            let cache = Arc::clone(&workspace_settings_cache);
            move || {
                let config = Arc::clone(&config);
                let auth = auth_manager.auth_cached();
                let cache = Arc::clone(&cache);
                async move {
                    workspace_settings::codex_plugins_enabled_for_workspace_or_default(
                        &config, auth.as_ref(), Some(&cache),
                    ).await
                }
            }
        }, Arc::clone(&plugins_changed));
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
            config_manager.clone(),
            Arc::clone(&workspace_settings_cache),
        );
        let catalog_processor = CatalogRequestProcessor::new(
            auth_manager.clone(),
            Arc::clone(&thread_manager),
            Arc::clone(&config),
            config_manager.clone(),
            workspace_settings_cache,
        );
        let command_exec_processor = CommandExecRequestProcessor::new(
            Arc::clone(&config),
            outgoing.clone(),
            config_manager.clone(),
        );
        let process_exec_processor = ProcessExecRequestProcessor::new(outgoing.clone());
        let initialize_processor = InitializeRequestProcessor::new(
            outgoing.clone(),
            analytics_events_client.clone(),
            Arc::clone(&config),
            config_manager.clone(),
            startup_notices,
            state_db.clone(),
            rpc_transport,
        );
        let marketplace_processor = MarketplaceRequestProcessor::new(
            Arc::clone(&config),
            config_manager.clone(),
            Arc::clone(&thread_manager),
        );
        let mcp_processor = McpRequestProcessor::new(
            Arc::clone(&thread_manager),
            config_manager.clone(),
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
            config_warnings,
        );
        let project_processor = ProjectRequestProcessor::new(
            Arc::clone(&thread_store),
            outgoing.clone(),
            Arc::clone(&thread_list_state_permit),
            thread_processor.background_tasks.clone(),
        );
        let turn_processor = TurnRequestProcessor::new(
            Arc::clone(&thread_manager),
            outgoing.clone(),
            analytics_events_client.clone(),
            config_manager.clone(),
            thread_state_manager,
            thread_processor.background_tasks.clone(),
        );
        let thread_queue_processor = ThreadQueueRequestProcessor::new(
            state_db,
            &thread_processor,
            turn_processor.clone(),
        );
        thread_queue_processor.start_shared_revision_observer();
        thread_processor.thread_queue_processor = Some(thread_queue_processor.clone());
        thread_manager
            .plugins_manager()
            .maybe_start_plugin_startup_tasks_for_config(
                &config.plugins_config_input(),
                auth_manager,
                config_manager.plugin_config_reload_for_cwd(config.cwd.clone()),
                Some(plugins_changed),
            );
        let config_processor = ConfigRequestProcessor::new(
            config_manager,
            thread_manager.clone(),
            analytics_events_client,
        );
        let fs_processor = FsRequestProcessor::new(
            Arc::clone(&environment_manager_for_requests),
            FsWatchManager::new(outgoing.clone()),
        );

        Self {
            outgoing,
            draining: AtomicBool::new(false),
            models_refresh_worker,
            _unreadable_rollout_notices: unreadable_rollout_notices,
            account_processor,
            apps_processor,
            catalog_processor,
            command_exec_processor,
            process_exec_processor,
            config_processor,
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
            request_serialization_queues: RequestSerializationQueues::default(),
            _managed_root_admission_reclaimer: managed_root_admission_reclaimer,
        }
    }

    pub async fn clear_runtime_references(&self) {
        self.models_refresh_worker.shutdown();
    }

    pub fn begin_drain(&self) {
        self.draining
            .store(true, std::sync::atomic::Ordering::Release);
        // A message queued from now on is stored, and the next start runs it.
        self.thread_queue_processor.shutdown_automatic_starts();
    }

    /// Freeze server-request issuance while standalone cleanup receives replies.
    pub fn stop_server_request_publication(&self) {
        self.outgoing.stop_server_request_publication();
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

    /// Call only after no request can start a thread or background task any
    /// more. Follow with `finish_shutdown_delivery`. An error means that a
    /// thread's persistence is unconfirmed; every step still ran.
    pub async fn drain_tasks_and_threads(&self) -> std::io::Result<()> {
        self.models_refresh_worker.shutdown_and_wait().await;
        self.thread_processor.drain_background_tasks().await;
        let result = self.thread_processor.shutdown_threads_with_result().await;
        self.thread_processor.wait_for_background_tasks().await;
        result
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
        let opened_threads = self
            .thread_processor
            .thread_state_manager
            .opened_thread_ids(connection_id)
            .await;
        self.outgoing
            .retire_connection_callbacks(connection_id, opened_threads)
            .await;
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
}


