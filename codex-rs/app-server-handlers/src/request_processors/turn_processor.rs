//! The turn processor's shared state, direct-input admission, activity, compaction.

mod input;
mod interrupt;
mod settings;
mod start;
mod steer;

pub(super) use self::start::{MAX_CLOSE_WAIT, QueuedTurnStartError, server_restarting, start_settles_by_itself, uncertain_submission};

use super::AnalyticsEventsClient;
use super::AnalyticsJsonRpcError;
use super::Arc;
use super::CancellationToken;
use super::CodexThread;
use super::ConfigManager;
use super::ConnectionRequestId;
use super::JSONRPCErrorError;
use super::OutgoingMessageSender;
use super::Result;
use super::TaskTracker;
use super::ThreadManager;
use super::ThreadStateManager;
use super::TurnCompactParams;
use super::TurnCompactResponse;
use super::invalid_request;
use super::thread_access::load_thread;
use super::thread_access::parse_thread_id_for_request;
use super::thread_access::thread_not_loaded;
use codex_app_server_protocol_types::TurnActivityReadParams;
use codex_app_server_protocol_types::TurnActivityReadResponse;
use codex_protocol::ThreadId;
use settings::ThreadSettingsBuildParams;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

const DIRECT_INPUT_TO_SPAWNED_WORKER_ERROR: &str =
    "direct app-server input is not allowed for spawned workers";
pub(super) fn task_wall_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Observations are not independent acceptance proof or client acknowledgements.
/// Wall time joins persisted/external evidence; elapsed time is same-process only.
pub(super) fn observe_task_boundary(
    thread_id: ThreadId,
    task_id: &str,
    turn_id: Option<&str>,
    phase: &str,
    at_unix_ms: u64,
    elapsed_ms: Option<u64>,
) {
    tracing::info!(target: "codex_task_observation", schema_version = 1,
        %thread_id, task_id, turn_id, phase, at_unix_ms, elapsed_ms,
        clock = "unix_wall_ms", "task boundary observation");
}

#[derive(Clone)]
pub(crate) struct TurnRequestProcessor {
    thread_manager: Arc<ThreadManager>,
    outgoing: Arc<OutgoingMessageSender>,
    analytics_events_client: AnalyticsEventsClient,
    config_manager: ConfigManager,
    thread_state_manager: ThreadStateManager,
    background_tasks: TaskTracker,
    held_turn_starts: start::HeldTurnStarts,
}

impl TurnRequestProcessor {
    pub(crate) async fn turn_start_cancellation(
        &self,
        thread_id: &str,
    ) -> Result<CancellationToken, JSONRPCErrorError> {
        let thread_id = parse_thread_id_for_request(thread_id)?;
        self.thread_manager.get_thread(thread_id).await
            .map_err(|err| invalid_request(thread_not_loaded(&err)))?;
        Ok(self.thread_state_manager.turn_start_cancellation(thread_id).await)
    }

    pub(crate) fn new(
        thread_manager: Arc<ThreadManager>,
        outgoing: Arc<OutgoingMessageSender>,
        analytics_events_client: AnalyticsEventsClient,
        config_manager: ConfigManager,
        thread_state_manager: ThreadStateManager,
        background_tasks: TaskTracker,
    ) -> Self {
        Self {
            thread_manager,
            outgoing,
            analytics_events_client,
            config_manager,
            thread_state_manager,
            background_tasks,
            held_turn_starts: Default::default(),
        }
    }

    fn track_error_response(
        &self,
        request_id: &ConnectionRequestId,
        error_type: Option<AnalyticsJsonRpcError>,
    ) {
        self.analytics_events_client.track_error_response(
            request_id.connection_id.0,
            request_id.request_id.clone(),
            error_type,
        );
    }

    async fn load_direct_input_thread(
        &self,
        thread_id: &str,
    ) -> Result<(ThreadId, Arc<CodexThread>), JSONRPCErrorError> {
        let (thread_id, thread) = load_thread(&self.thread_manager, thread_id).await?;
        if !thread
            .config_snapshot()
            .await
            .session_source
            .accepts_direct_user_input()
        {
            return Err(invalid_request(DIRECT_INPUT_TO_SPAWNED_WORKER_ERROR));
        }
        Ok((thread_id, thread))
    }

    pub(crate) async fn turn_activity_read(
        &self,
        params: TurnActivityReadParams,
    ) -> Result<TurnActivityReadResponse, JSONRPCErrorError> {
        let thread_id = parse_thread_id_for_request(&params.thread_id)?;
        let snapshot = match self.thread_manager.get_thread(thread_id).await {
            Ok(thread) => thread.live_turn_activity(&params.turn_id).await,
            Err(_) => None,
        };
        let (activity_timeline, operations) = snapshot.unzip();
        Ok(TurnActivityReadResponse { activity_timeline, operations })
    }

    pub(crate) async fn turn_compact(
        &self,
        params: TurnCompactParams,
    ) -> Result<TurnCompactResponse, JSONRPCErrorError> {
        let (_, thread) = self.load_direct_input_thread(&params.thread_id).await?;
        thread
            .request_turn_compaction(&params.expected_turn_id)
            .await
            .map_err(|err| invalid_request(err.to_string()))?;
        Ok(TurnCompactResponse {
            turn_id: params.expected_turn_id,
        })
    }

}
