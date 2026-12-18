mod bug_dispatch;
mod input;
mod settings;
mod start;

pub(super) use self::start::QueuedTurnStartError;

use self::input::map_additional_context;
use self::input::validate_user_input_image_urls;

use self::bug_dispatch::BugDispatch;
use super::AbsolutePathBuf;
use super::AnalyticsEventsClient;
use super::AnalyticsJsonRpcError;
use super::Arc;
use super::CancellationToken;
use super::ClientResponsePayload;
use super::CodexErrorInfo;
use super::CodexResult;
use super::CodexThread;
use super::Config;
use super::ConfigManager;
use super::ConnectionRequestId;
use super::CoreInputItem;
use super::InputError;
use super::JSONRPCErrorError;
use super::Op;
use super::OutgoingMessageSender;
use super::Personality;
use super::ReasoningEffort;
use super::ReasoningSummary;
use super::Result;
use super::SteerInputError;
use super::TaskTracker;
use super::ThreadManager;
use super::ThreadStateManager;
use super::TurnError;
use super::TurnInterruptParams;
use super::TurnInterruptResponse;
use super::TurnStatus;
use super::TurnSteerParams;
use super::TurnSteerRequestError;
use super::TurnSteerResponse;
use super::V2UserInput;
use super::internal_error;
use super::invalid_request;
use codex_protocol::ThreadId;
use codex_protocol::protocol::AdditionalContextEntry as CoreAdditionalContextEntry;
use indexmap::IndexMap;
use tracing::Instrument;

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

fn validate_turn_interrupt_target(
    latest_turn: Option<(&str, &TurnStatus)>,
    is_running: bool,
    requested_turn_id: &str,
) -> Result<(), JSONRPCErrorError> {
    if let Some((latest_turn_id, status)) = latest_turn {
        if *status != TurnStatus::InProgress {
            return Err(invalid_request("no active turn to interrupt"));
        }
        if latest_turn_id != requested_turn_id {
            return Err(invalid_request(format!(
                "expected active turn id {requested_turn_id} but found {latest_turn_id}"
            )));
        }
    } else if !is_running {
        return Err(invalid_request("no active turn to interrupt"));
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct TurnRequestProcessor {
    thread_manager: Arc<ThreadManager>,
    outgoing: Arc<OutgoingMessageSender>,
    analytics_events_client: AnalyticsEventsClient,
    config: Arc<Config>,
    config_manager: ConfigManager,
    thread_state_manager: ThreadStateManager,
    bug_worker_shutdown: CancellationToken,
    bug_dispatch: Arc<BugDispatch>,
    background_tasks: TaskTracker,
}

fn steer_input_error(err: SteerInputError) -> (JSONRPCErrorError, Option<AnalyticsJsonRpcError>) {
    let (message, data, error_type) = match err {
        SteerInputError::ReceiptUnavailable { message } => return (internal_error(message), None),
        SteerInputError::IdempotencyConflict => return (
            invalid_request("clientUserMessageId was already used with different steering contents"), None,
        ),
        SteerInputError::AdditionalContextUnavailable { message } => {
            return (internal_error(message), None);
        }
        SteerInputError::NoActiveTurn(_) => (
            "no active turn to steer".to_string(),
            Some(serde_json::json!({"reason": "noActiveTurn"})),
            Some(AnalyticsJsonRpcError::TurnSteer(
                TurnSteerRequestError::NoActiveTurn,
            )),
        ),
        SteerInputError::ExpectedTurnMismatch { expected, actual } => (
            format!("expected active turn id `{expected}` but found `{actual}`"),
            Some(serde_json::json!({
                "reason": "expectedTurnMismatch",
                "expectedTurnId": expected,
                "actualTurnId": actual,
            })),
            Some(AnalyticsJsonRpcError::TurnSteer(
                TurnSteerRequestError::ExpectedTurnMismatch,
            )),
        ),
        SteerInputError::ActiveTurnNotSteerable { turn_kind } => {
            let (message, turn_steer_error) = match turn_kind {
                codex_protocol::protocol::NonSteerableTurnKind::Review => (
                    "cannot steer a review turn".to_string(),
                    TurnSteerRequestError::NonSteerableReview,
                ),
                codex_protocol::protocol::NonSteerableTurnKind::Compact => (
                    "cannot steer a compact turn".to_string(),
                    TurnSteerRequestError::NonSteerableCompact,
                ),
            };
            let error = TurnError {
                message: message.clone(),
                codex_error_info: Some(CodexErrorInfo::ActiveTurnNotSteerable {
                    turn_kind: turn_kind.into(),
                }),
                additional_details: None,
            };
            let data = match serde_json::to_value(error) {
                Ok(data) => Some(data),
                Err(error) => {
                    tracing::error!(
                        ?error,
                        "failed to serialize active-turn-not-steerable turn error"
                    );
                    None
                }
            };
            (
                message,
                data,
                Some(AnalyticsJsonRpcError::TurnSteer(turn_steer_error)),
            )
        }
        SteerInputError::EmptyInput => (
            "input must not be empty".to_string(),
            Some(serde_json::json!({"reason": "emptyInput"})),
            Some(AnalyticsJsonRpcError::Input(InputError::Empty)),
        ),
        SteerInputError::PendingInputLimitExceeded {
            max_items,
            max_bytes,
        } => (
            format!(
                "pending input limit exceeded (maximum {max_items} items or {max_bytes} bytes)"
            ),
            Some(serde_json::json!({
                "reason": "pendingInputLimitExceeded",
                "maxItems": max_items,
                "maxBytes": max_bytes,
            })),
            None,
        ),
    };
    let mut error = invalid_request(message);
    error.data = data;
    (error, error_type)
}

struct ThreadSettingsBuildParams {
    cwd: Option<AbsolutePathBuf>,
    runtime_workspace_roots: Option<Vec<AbsolutePathBuf>>,
    approval_policy: Option<codex_app_server_protocol_types::AskForApproval>,
    permissions: Option<String>,
    model: Option<String>,
    service_tier: Option<Option<String>>,
    effort: Option<ReasoningEffort>,
    summary: Option<ReasoningSummary>,
    personality: Option<Personality>,
}

impl TurnRequestProcessor {
    pub(crate) async fn turn_start_cancellation(
        &self,
        thread_id: &str,
    ) -> Result<CancellationToken, JSONRPCErrorError> {
        let thread_id = ThreadId::from_string(thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;
        self.thread_manager.get_thread(thread_id).await
            .map_err(|err| invalid_request(format!("thread not loaded: {err}")))?;
        Ok(self.thread_state_manager.turn_start_cancellation(thread_id).await)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        thread_manager: Arc<ThreadManager>,
        outgoing: Arc<OutgoingMessageSender>,
        analytics_events_client: AnalyticsEventsClient,
        config: Arc<Config>,
        config_manager: ConfigManager,
        thread_state_manager: ThreadStateManager,
        bug_worker_shutdown: CancellationToken,
        background_tasks: TaskTracker,
    ) -> Self {
        Self {
            thread_manager,
            outgoing,
            analytics_events_client,
            config,
            config_manager,
            thread_state_manager,
            bug_worker_shutdown,
            bug_dispatch: Arc::new(BugDispatch::new()),
            background_tasks,
        }
    }

    pub(crate) async fn turn_steer(
        &self,
        request_id: &ConnectionRequestId,
        mut params: TurnSteerParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        validate_user_input_image_urls(&params.input).inspect_err(|_| {
            self.track_error_response(request_id, /*error_type*/ None);
        })?;
        let additional_context = map_additional_context(params.additional_context.take())
            .inspect_err(|_| {
                self.track_error_response(request_id, /*error_type*/ None);
            })?;
        self.turn_steer_inner(request_id, params, additional_context)
            .await
            .map(|response| Some(response.into()))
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

    async fn load_thread(
        &self,
        thread_id: &str,
    ) -> Result<(ThreadId, Arc<CodexThread>), JSONRPCErrorError> {
        // Resolve the core conversation handle from a v2 thread id string.
        let thread_id = ThreadId::from_string(thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;

        let thread = self
            .thread_manager
            .get_thread(thread_id)
            .await
            .map_err(|_| invalid_request(format!("thread not found: {thread_id}")))?;

        Ok((thread_id, thread))
    }

    async fn ensure_direct_input_allowed(
        &self,
        request_id: &ConnectionRequestId,
        thread: &CodexThread,
    ) -> Result<(), JSONRPCErrorError> {
        if !thread
            .config_snapshot()
            .await
            .session_source
            .accepts_direct_user_input()
        {
            let error = invalid_request(DIRECT_INPUT_TO_SPAWNED_WORKER_ERROR);
            self.track_error_response(request_id, /*error_type*/ None);
            return Err(error);
        }

        Ok(())
    }

    async fn request_trace_context(
        &self,
        request_id: &ConnectionRequestId,
    ) -> Option<codex_protocol::protocol::W3cTraceContext> {
        self.outgoing.request_trace_context(request_id).await
    }

    async fn submit_core_op(
        &self,
        request_id: &ConnectionRequestId,
        thread: &CodexThread,
        op: Op,
    ) -> CodexResult<String> {
        thread
            .submit_with_trace(op, self.request_trace_context(request_id).await)
            .await
    }

    async fn set_app_server_client_info(
        thread: &CodexThread,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
    ) -> Result<(), JSONRPCErrorError> {
        thread
            .set_app_server_client_info(
                app_server_client_name,
                app_server_client_version,
                MCP_ELICITATIONS_AUTO_DENY,
            )
            .await
            .map_err(|err| internal_error(format!("failed to set app server client info: {err}")))
    }

    async fn turn_steer_inner(
        &self,
        request_id: &ConnectionRequestId,
        params: TurnSteerParams,
        additional_context: IndexMap<String, CoreAdditionalContextEntry>,
    ) -> Result<TurnSteerResponse, JSONRPCErrorError> {
        let (_, thread) = self.load_thread(&params.thread_id).await.inspect_err(|_| {
            self.track_error_response(request_id, /*error_type*/ None);
        })?;
        self.ensure_direct_input_allowed(request_id, thread.as_ref())
            .await?;

        if params.expected_turn_id.is_empty() {
            self.track_error_response(request_id, /*error_type*/ None);
            return Err(invalid_request("expectedTurnId must not be empty"));
        }
        self.outgoing
            .record_request_turn_id(request_id, &params.expected_turn_id)
            .await;
        if let Err(error) = Self::validate_v2_input_limit(&params.input) {
            self.track_error_response(
                request_id,
                Some(AnalyticsJsonRpcError::Input(InputError::TooLarge)),
            );
            return Err(error);
        }

        let mapped_items: Vec<CoreInputItem> = params
            .input
            .into_iter()
            .map(V2UserInput::into_core)
            .collect();
        let turn_id = thread
            .steer_input(
                mapped_items,
                additional_context,
                Some(&params.expected_turn_id),
                params.client_user_message_id,
                params.responsesapi_client_metadata,
            )
            .await
            .map_err(|err| {
                let (error, error_type) = steer_input_error(err);
                self.track_error_response(request_id, error_type);
                error
            })?;
        Ok(TurnSteerResponse { turn_id })
    }

    pub(crate) async fn turn_interrupt(
        &self,
        request_id: &ConnectionRequestId,
        params: TurnInterruptParams,
        queue: &super::ThreadQueueRequestProcessor,
    ) -> Result<Option<TurnInterruptResponse>, JSONRPCErrorError> {
        let TurnInterruptParams { thread_id, turn_id } = params;
        let is_startup_interrupt = turn_id.is_empty();

        let (thread_uuid, thread) = self.load_thread(&thread_id).await?;

        if is_startup_interrupt {
            let thread_state_manager = self.thread_state_manager.clone();
            let request_id = request_id.clone();
            let queue = queue.clone();
            // Own revocation and queue settlement together. Disconnect can
            // drop the ACK waiter, but must not interrupt an accepted Stop.
            return self
                .background_tasks
                .spawn(
                    async move {
                        let observation = codex_protocol::timing::observations::Span::start_queued(
                            "cancel_startup", &thread_id, "", &request_id.request_id.to_string(),
                            serde_json::json!({"connection_id":request_id.connection_id.0,
                                "boundary":"startup_installation_fence_not_unbounded_cleanup"}));
                        let active_turn = {
                            let state = thread_state_manager.thread_state(thread_uuid).await;
                            state.lock().await.in_progress_turn_id().map(str::to_owned)
                        };
                        let pending_turn = thread_state_manager.cancel_pending_turn_starts(thread_uuid).await;
                        let (_, claimed_compact) = thread.cancel_pending_manual_compacts(None);
                        // A stale app-server startup claim must not hide a
                        // different turn already installed in core.
                        let target = thread.active_turn_id().await.or_else(|| pending_turn.clone()).or(active_turn);
                        for revoked in pending_turn.as_deref().into_iter().chain(
                            target.as_deref().filter(|id| Some(*id) != pending_turn.as_deref()),
                        ) {
                            // Co-record revocation before reporting Stop. Recovery must not
                            // resurrect accepted initial input from either cancelled owner.
                            thread.cancel_start_input_receipts(revoked).await.map_err(|error| {
                                internal_error(format!("failed to persist startup cancellation: {error}"))
                            })?;
                        }
                        // Wait only for the installation fence, not for unbounded cleanup.
                        // Older preparations carry the revoked token even if not yet in core.
                        thread.wait_for_startup_cancellation().await.map_err(|error| {
                            internal_error(format!("failed to fence startup interrupt: {error}"))
                        })?;
                        // A compaction that claimed dispatch could have been
                        // replacing the earlier active turn at the first snapshot.
                        // Recheck only this previously identified successor.
                        let target = if let Some(claimed) = claimed_compact
                            && thread.active_turn_id().await.as_deref() == Some(claimed.as_str())
                        {
                            Some(claimed)
                        } else {
                            target
                        };
                        if let Some(target) = target {
                            let interrupted = thread.interrupt_turn_if_active(&target).await.map_err(|error| {
                                internal_error(format!("failed to interrupt startup turn: {error}"))
                            })?;
                            if !interrupted && thread.active_turn_id().await.is_none() {
                                thread
                                    .interrupt_agents_left_running_by_failed_turn(Some(&target))
                                    .await;
                            }
                        } else {
                            // No turn to stop: Stop still reaches agents that a turn which
                            // ended on an error left running.
                            thread.interrupt_agents_left_running_by_failed_turn(None).await;
                        }
                        queue.pause_with_result(thread_uuid).await?;
                        observation.finish("fenced_and_queue_paused", serde_json::Value::Null);
                        Ok(Some(TurnInterruptResponse {}))
                    }
                    .in_current_span(),
                )
                .await
                .map_err(|error| internal_error(format!("startup interrupt task failed: {error}")))?;
        }

        let (cancelled_compact, claimed_compact) = thread.cancel_pending_manual_compacts(Some(&turn_id));
        if cancelled_compact {
            // Once revocation wins, its queue pause belongs to the runtime,
            // even if the connection drops before request bookkeeping or ACK.
            let pause = queue.pause_with_result(thread_uuid);
            self.outgoing.record_request_turn_id(request_id, &turn_id).await;
            pause.await?;
            return Ok(Some(TurnInterruptResponse {}));
        }
        if claimed_compact.is_some() {
            thread.wait_for_startup_cancellation().await.map_err(|error| {
                internal_error(format!("compaction dispatch is still pending: {error}"))
            })?;
        }

        // Record active-turn interrupts so we can reply when the terminal event arrives.
        let interrupt_reservation = {
            let thread_state = self.thread_state_manager.thread_state(thread_uuid).await;
            let core_turn_id = thread.active_turn_id().await;
            // An idle Stop may retry the exact failed turn, but must never target
            // a different remembered turn or bypass the active-turn ID check.
            if core_turn_id.is_none()
                && thread
                    .interrupt_agents_left_running_by_failed_turn(Some(&turn_id))
                    .await
            {
                return Ok(Some(TurnInterruptResponse {}));
            }
            let reservation = {
                let mut thread_state = thread_state.lock().await;
                validate_turn_interrupt_target(
                    core_turn_id.as_deref().map(|id| (id, &TurnStatus::InProgress)),
                    core_turn_id.is_some(),
                    &turn_id,
                )?;
                thread_state.reserve_interrupt(request_id.clone(), turn_id.clone())
            };

            self.outgoing
                .record_request_turn_id(request_id, &turn_id)
                .await;
            reservation
        };
        // Core checks identity while claiming terminal ownership. A completed
        // target must never turn this request into an interrupt of its successor.
        let observation = codex_protocol::timing::observations::Span::start_queued(
            "cancel_turn", &thread_id, &turn_id, &request_id.request_id.to_string(),
            serde_json::json!({"connection_id":request_id.connection_id.0,
                "boundary":"core_interrupt_owner_not_client_ack"}));
        let interrupted = match thread.interrupt_turn_if_active(&turn_id).await {
            Ok(interrupted) => interrupted,
            Err(error) => {
                let state = self.thread_state_manager.thread_state(thread_uuid).await;
                let needs_response = state.lock().await.finish_interrupt(request_id);
                drop(interrupt_reservation);
                return if needs_response {
                    Err(internal_error(error.to_string()))
                } else {
                    Ok(None)
                };
            }
        };
        observation.finish(if interrupted { "interrupt_claimed" } else { "target_no_longer_active" },
            serde_json::Value::Null);
        if interrupted {
            // Let the listener acknowledge after terminal side effects (including
            // pausing queued prompts) have been persisted.
            interrupt_reservation.disarm();
            return Ok(None);
        }
        let state = self.thread_state_manager.thread_state(thread_uuid).await;
        let needs_response = state.lock().await.finish_interrupt(request_id);
        drop(interrupt_reservation);
        // The exact target may have failed between validation and core's
        // interrupt claim. Do not turn this into a Stop for its successor.
        if needs_response && thread.active_turn_id().await.is_none() {
            thread
                .interrupt_agents_left_running_by_failed_turn(Some(&turn_id))
                .await;
        }
        Ok(needs_response.then_some(TurnInterruptResponse {}))
    }
}

const MCP_ELICITATIONS_AUTO_DENY: bool = false;
