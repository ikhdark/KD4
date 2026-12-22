mod fingerprint;

use super::ThreadSettingsBuildParams;
use super::TurnRequestProcessor;
use super::input::map_additional_context;
use super::input::validate_user_input_image_urls;
use super::observe_task_boundary;
use super::settings::remote_project_folder;
use super::task_wall_time_ms;
use codex_protocol::ThreadId;
use codex_protocol::protocol::AdditionalContextEntry as CoreAdditionalContextEntry;
use crate::request_processors::AnalyticsJsonRpcError;
use crate::request_processors::Arc;
use crate::request_processors::CancellationToken;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::CodexErr;
use crate::request_processors::CodexThread;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::CoreInputItem;
use crate::request_processors::InputError;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Op;
use crate::request_processors::Result;
use crate::request_processors::TaskTracker;
use crate::request_processors::ThreadStateManager;
use crate::request_processors::Turn;
use crate::request_processors::TurnError;
use crate::request_processors::TurnItemsView;
use crate::request_processors::TurnStartParams;
use crate::request_processors::TurnStartResponse;
use crate::request_processors::TurnStatus;
use crate::request_processors::V2UserInput;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::resolve_request_cwd;
use crate::request_processors::thread_access::set_app_server_client_info;
use crate::thread_state::DirectTurnStartRegistration;
use crate::thread_state::PendingDirectTurnStart;
use indexmap::IndexMap;
use serde_json::Value;
use tracing::Instrument;

// Bound only the start request's observation, never the original terminal owner.
const TURN_START_FINALIZATION_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
// Bound a re-sent start's wait for the start it repeats to reach core.
const TURN_START_RESEND_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
enum TurnStartReason {
    ActiveTurnInProgress,
    IdenticalTaskInFlight,
    TurnStartCancelled,
    SubmissionOutcomeUnknown,
    TurnFinalizationPending,
}

fn active_turn_in_progress_error(turn_id: Option<&str>) -> JSONRPCErrorError {
    let mut error = invalid_request(
        "thread already has an active turn; use turn/steer to add input to that turn",
    );
    let mut data = serde_json::json!({ "reason": TurnStartReason::ActiveTurnInProgress });
    if let (Some(turn_id), Value::Object(data)) = (turn_id, &mut data) {
        data.insert("turnId".to_string(), Value::String(turn_id.to_string()));
    }
    error.data = Some(data);
    error
}

fn validate_turn_start_target(active_turn_id: Option<&str>) -> Result<(), JSONRPCErrorError> {
    if active_turn_id.is_some() {
        return Err(active_turn_in_progress_error(active_turn_id));
    }
    Ok(())
}

fn identical_task_in_flight_error(
    existing: &crate::thread_state::InFlightTaskReference,
) -> JSONRPCErrorError {
    let mut error = invalid_request(
        "an identical task is already running; attach to the existing task or wait for it to finish",
    );
    error.data = Some(serde_json::json!({
        "reason": TurnStartReason::IdenticalTaskInFlight,
        "threadId": existing.thread_id.to_string(),
        "turnId": existing.turn_id,
    }));
    error
}

fn in_flight_task_capacity_error() -> JSONRPCErrorError {
    codex_app_server_protocol_types::overloaded_error(
        codex_app_server_protocol_types::OverloadReason::InFlightTaskCapacity,
        "too many distinct tasks are already running; retry after an active task completes",
    )
}

struct TurnStartPreparationGuard {
    manager: ThreadStateManager,
    background_tasks: TaskTracker,
    thread_id: ThreadId,
    turn_id: String,
    armed: bool,
}

impl TurnStartPreparationGuard {
    fn disarm(&mut self) { self.armed = false; }
}

impl Drop for TurnStartPreparationGuard {
    fn drop(&mut self) {
        if self.armed {
            let manager = self.manager.clone();
            let thread_id = self.thread_id;
            let turn_id = self.turn_id.clone();
            self.background_tasks.spawn(async move {
                manager.release_turn_start(thread_id, &turn_id).await;
            });
        }
    }
}

enum TurnStartAdmission {
    Claimed(TurnStartPreparationGuard),
    Replay(String),
}

async fn claim_turn_start_before_connection_updates<F, Fut>(
    (thread_state_manager, background_tasks): (&ThreadStateManager, &TaskTracker),
    task_fingerprint: Option<&str>,
    (thread_id, turn_id): (ThreadId, &str),
    client_submission: Option<(&str, &str)>,
    request_identity: Option<&str>,
    pending_direct: Option<&PendingDirectTurnStart>,
    apply_connection_updates: F,
) -> Result<TurnStartAdmission, JSONRPCErrorError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), JSONRPCErrorError>>,
{
    match thread_state_manager
        .claim_turn_start(task_fingerprint, thread_id, turn_id, client_submission, request_identity, pending_direct)
        .await
    {
        crate::thread_state::TurnStartClaim::Claimed => {}
        crate::thread_state::TurnStartClaim::Cancelled => return Err(direct_turn_start_cancelled_error()),
        crate::thread_state::TurnStartClaim::Replay(original) => return Ok(TurnStartAdmission::Replay(original)),
        crate::thread_state::TurnStartClaim::SubmissionConflict => {
            return Err(invalid_request("clientUserMessageId was already used with different turn/start contents"));
        }
        crate::thread_state::TurnStartClaim::IdenticalTask(existing) => {
            tracing::info!(target: "codex_task_observation", %thread_id, existing_thread_id = %existing.thread_id,
                existing_turn_id = %existing.turn_id, "turn/start rejected: identical task in flight");
            return Err(identical_task_in_flight_error(&existing));
        }
        crate::thread_state::TurnStartClaim::ActiveTurn(existing) => {
            tracing::info!(target: "codex_task_observation", %thread_id, active_turn_id = %existing.turn_id,
                "turn/start rejected: thread has a turn start in flight");
            return Err(active_turn_in_progress_error(Some(&existing.turn_id)));
        }
        crate::thread_state::TurnStartClaim::CapacityExceeded => {
            return Err(in_flight_task_capacity_error());
        }
    }

    // Until submission begins, a panic or dropped future owns no core turn.
    // Release only that preparation claim, on the existing shutdown tracker.
    let mut preparation = TurnStartPreparationGuard {
        manager: thread_state_manager.clone(), background_tasks: background_tasks.clone(),
        thread_id, turn_id: turn_id.to_owned(), armed: true,
    };
    if let Err(error) = apply_connection_updates().await {
        preparation.disarm();
        thread_state_manager
            .release_turn_start(thread_id, turn_id)
            .await;
        return Err(error);
    }

    Ok(TurnStartAdmission::Claimed(preparation))
}

fn direct_turn_start_cancelled_error() -> JSONRPCErrorError {
    let mut error = invalid_request("turn start was cancelled before dispatch");
    error.data = Some(serde_json::json!({"reason": TurnStartReason::TurnStartCancelled}));
    error
}

pub(in crate::request_processors) enum QueuedTurnStartError {
    Refused(JSONRPCErrorError),
    OutcomeUnknown(JSONRPCErrorError),
}

impl QueuedTurnStartError {
    fn into_rpc_error(self) -> JSONRPCErrorError {
        match self {
            Self::Refused(error) => error,
            Self::OutcomeUnknown(error) => uncertain_submission(error, None),
        }
    }
}

pub(in crate::request_processors) fn uncertain_submission(
    mut error: JSONRPCErrorError,
    turn_id: Option<&str>,
) -> JSONRPCErrorError {
    let data = error.data.get_or_insert_with(|| serde_json::json!({}));
    if !data.is_object() {
        *data = serde_json::json!({"cause": data.take()});
    }
    let unknown = serde_json::json!(TurnStartReason::SubmissionOutcomeUnknown);
    if data["reason"] != unknown {
        if let Some(reason) = data.get("reason").cloned() {
            data["causeReason"] = reason;
        }
        data["reason"] = unknown;
    }
    if let Some(id) = turn_id && data.get("turnId").is_none() {
        data["turnId"] = id.into();
    }
    error
}

// Fallible preparation steps before calling core can only refuse this start.
impl From<JSONRPCErrorError> for QueuedTurnStartError {
    fn from(error: JSONRPCErrorError) -> Self {
        Self::Refused(error)
    }
}

async fn release_turn_start_after_submission_error(
    thread_state_manager: &ThreadStateManager,
    thread_id: ThreadId,
    turn_id: &str,
    err: CodexErr,
) -> JSONRPCErrorError {
    thread_state_manager
        .release_turn_start(thread_id, turn_id)
        .await;
    match err {
        CodexErr::InvalidRequest(message) => invalid_request(message),
        err => internal_error(format!("failed to start turn: {err}")),
    }
}

impl TurnRequestProcessor {
    pub(crate) async fn turn_start(
        &self,
        request_id: ConnectionRequestId,
        mut params: TurnStartParams,
        (app_server_client_name, app_server_client_version): (Option<String>, Option<String>),
        supports_openai_form_elicitation: bool,
        cancellation: Option<CancellationToken>,
        direct_start: DirectTurnStartRegistration,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        // The original queue/handler retains the registration. Only a winning
        // exact cancellation can wake this branch; it cannot win after claim.
        let result = tokio::select! {
            biased;
            _ = direct_start.pending.cancelled() => Err(direct_turn_start_cancelled_error()),
            result = async {
                if params.output_schema.as_ref().is_some_and(|schema| !schema.is_object()) {
                    return Err(invalid_request("outputSchema must be a JSON Schema object"));
                }
                validate_user_input_image_urls(&params.input)?;
                let additional_context = map_additional_context(params.additional_context.take())?;
                self.turn_start_inner(
                    request_id,
                    params,
                    additional_context,
                    (app_server_client_name, app_server_client_version),
                    supports_openai_form_elicitation,
                    /*reserved_turn_id*/ None,
                    cancellation,
                    Some(Arc::clone(&direct_start.pending)),
                )
                .await
                .map(|response| Some(response.into()))
                .map_err(QueuedTurnStartError::into_rpc_error)
            } => result,
        };
        if !direct_start.pending.finish_without_cancellation() {
            return Err(direct_turn_start_cancelled_error());
        }
        result
    }

    pub(in crate::request_processors) async fn start_queued_turn(
        &self,
        request_id: ConnectionRequestId,
        mut params: TurnStartParams,
        (client_name, client_version): (Option<String>, Option<String>),
        supports_openai_form_elicitation: bool,
        turn_id: String,
        cancellation: Option<CancellationToken>,
    ) -> Result<TurnStartResponse, QueuedTurnStartError> {
        Self::validate_queue_input(&params.input)?;
        let additional_context = map_additional_context(params.additional_context.take())?;
        self.turn_start_inner(
            request_id,
            params,
            additional_context,
            (client_name, client_version),
            supports_openai_form_elicitation,
            Some(turn_id),
            cancellation,
            /*pending_direct*/ None,
        )
        .await
    }

    pub(in crate::request_processors) async fn replay_turn_start(
        &self,
        request_id: &ConnectionRequestId,
        thread_id: ThreadId,
        thread: &CodexThread,
        turn_id: String,
    ) -> Result<TurnStartResponse, JSONRPCErrorError> {
        self.replay_turn_start_with_alias(request_id, thread_id, thread, turn_id, None)
            .await
    }

    async fn replay_turn_start_with_alias(
        &self,
        request_id: &ConnectionRequestId,
        thread_id: ThreadId,
        thread: &CodexThread,
        turn_id: String,
        client_submission: Option<(&str, &str)>,
    ) -> Result<TurnStartResponse, JSONRPCErrorError> {
        self.thread_state_manager
            .wait_turn_start_answered(thread_id, &turn_id, TURN_START_RESEND_WAIT_TIMEOUT)
            .await;
        let turn = self.reconcile_turn_start(thread_id, thread, &turn_id).await
            .map_err(|error| uncertain_submission(error, Some(&turn_id)))?;
        if let Some((client_id, fingerprint)) = client_submission {
            thread.bind_start_input_replay_alias(client_id, fingerprint, &turn_id).await
                .map_err(|error| match error {
                    CodexErr::InvalidRequest(message) => invalid_request(message),
                    error => internal_error(format!("failed to bind turn/start replay alias: {error}")),
                })
                .map_err(|error| uncertain_submission(error, Some(&turn_id)))?;
        }
        self.outgoing.record_turn_start_scope(request_id, thread_id, &turn_id).await;
        Ok(TurnStartResponse { turn })
    }

    async fn reconcile_turn_start(
        &self,
        thread_id: ThreadId,
        thread: &CodexThread,
        turn_id: &str,
    ) -> Result<Turn, JSONRPCErrorError> {
        let terminal = thread.turn_terminal_event(turn_id).await
            .map_err(|error| internal_error(format!("failed to reconcile original turn: {error}")))?;
        let active = {
            let state = self.thread_state_manager.thread_state(thread_id).await;
            state.lock().await.indexed_turn_snapshot(turn_id)
        };
        let mut turn = Turn { id: turn_id.to_owned(), items: vec![], items_view: TurnItemsView::NotLoaded,
            error: None, status: TurnStatus::InProgress, started_at: None, completed_at: None,
            duration_ms: None, timing: None, surfaced_result: None };
        if terminal.is_none() && let Some(snapshot) = active.as_ref()
            && snapshot.status != TurnStatus::InProgress
        {
            return Ok(snapshot.clone());
        }
        match terminal {
            Some(codex_protocol::protocol::EventMsg::TurnComplete(event)) => {
                turn.status = if event.error.is_some() { TurnStatus::Failed } else { TurnStatus::Completed };
                turn.error = event.error.map(|error| TurnError { message: error.message,
                    codex_error_info: error.codex_error_info.map(Into::into), additional_details: None });
                turn.completed_at = event.completed_at;
                turn.duration_ms = event.duration_ms;
                turn.timing = event.timing.map(|timing| *timing);
                turn.surfaced_result = event.surfaced_result;
            }
            Some(codex_protocol::protocol::EventMsg::TurnAborted(event)) => {
                turn.status = codex_app_server_protocol_projection::turn_abort_status(&event.reason);
                if turn.status == TurnStatus::Failed {
                    turn.error = active.as_ref().and_then(|snapshot| snapshot.error.clone());
                    if turn.error.is_none() && thread.rollout_path().is_some() {
                        // A cold retry may not have a listener projection. The
                        // terminal event itself does not carry the earlier Error.
                        match thread.load_history(/*include_archived*/ false).await {
                            Ok(history) => {
                                turn.error = codex_app_server_protocol_projection::build_turns_from_rollout_items_with_items_view(
                                    &history.items, TurnItemsView::NotLoaded,
                                ).into_iter().find(|snapshot| snapshot.id == turn_id)
                                    .and_then(|snapshot| snapshot.error);
                            }
                            Err(error) => tracing::debug!(target: "codex_app_server_handlers::request_processors::turn_processor", %error, %turn_id, "could not recover aborted turn error detail"),
                        }
                    }
                }
                turn.completed_at = event.completed_at;
                turn.duration_ms = event.duration_ms;
                turn.timing = event.timing.map(|timing| *timing);
            }
            _ if active.is_some() || thread.active_turn_id().await.as_deref() == Some(turn_id) => {}
            _ => return Err(invalid_request("the original submission outcome is uncertain; it was not executed again")),
        }
        Ok(turn)
    }

    #[allow(clippy::too_many_arguments)]
    async fn turn_start_inner(
        &self,
        request_id: ConnectionRequestId,
        params: TurnStartParams,
        additional_context: IndexMap<String, CoreAdditionalContextEntry>,
        app_server_client_info: (Option<String>, Option<String>),
        supports_openai_form_elicitation: bool,
        reserved_turn_id: Option<String>,
        cancellation: Option<CancellationToken>,
        pending_direct: Option<Arc<PendingDirectTurnStart>>,
    ) -> Result<TurnStartResponse, QueuedTurnStartError> {
        let cancellation = match cancellation {
            Some(token) => token,
            None => self.turn_start_cancellation(&params.thread_id).await?,
        };
        if cancellation.is_cancelled() {
            return Err(invalid_request("turn start was cancelled by startup interrupt").into());
        }
        let (app_server_client_name, app_server_client_version) = app_server_client_info;
        let received_at = std::time::Instant::now();
        let (thread_id, thread) = self
            .load_direct_input_thread(&params.thread_id)
            .await
            .inspect_err(|_| {
                self.track_error_response(&request_id, /*error_type*/ None);
            })?;
        if let Err(error) = Self::validate_v2_input_limit(&params.input) {
            self.track_error_response(
                &request_id,
                Some(AnalyticsJsonRpcError::Input(InputError::TooLarge)),
            );
            return Err(error.into());
        }
        let submission_fingerprint = if params.client_user_message_id.is_some() {
            Some(fingerprint::submission_fingerprint(&params, &additional_context)?)
        } else { None };
        if let (Some(client_id), Some(fingerprint)) = (&params.client_user_message_id, &submission_fingerprint)
            && let Some(original) = thread.find_start_input_receipt(client_id, fingerprint).await
                .map_err(|error| match error { CodexErr::InvalidRequest(message) => invalid_request(message), error => internal_error(error.to_string()) })?
        {
            if pending_direct.as_ref().is_some_and(|pending| !pending.try_claim()) {
                return Err(direct_turn_start_cancelled_error().into());
            }
            return self.replay_turn_start(&request_id, thread_id, thread.as_ref(), original)
                .await
                .map_err(QueuedTurnStartError::OutcomeUnknown);
        }
        if let (Some(client_id), Some(fingerprint)) = (&params.client_user_message_id, &submission_fingerprint)
            && let Some(original) = self.thread_state_manager.pending_client_submission(thread_id, client_id, fingerprint).await
                .map_err(|()| invalid_request("clientUserMessageId was already used with different turn/start contents"))?
        {
            if pending_direct.as_ref().is_some_and(|pending| !pending.try_claim()) {
                return Err(direct_turn_start_cancelled_error().into());
            }
            return self.replay_turn_start(&request_id, thread_id, thread.as_ref(), original)
                .await
                .map_err(QueuedTurnStartError::OutcomeUnknown);
        }
        let queued = reserved_turn_id.is_some();
        // A client that stopped waiting for a slow start sends the same request
        // again under a new clientUserMessageId. Attach it to the turn it
        // repeats: rejecting it reports a failure for input that is running.
        if !queued
            && let Some((identity, original)) =
                self.thread_state_manager.resendable_turn_start(thread_id).await
            && fingerprint::resend_identity(&params, &additional_context)
                .as_deref()
                == Some(identity.as_str())
        {
            if pending_direct.as_ref().is_some_and(|pending| !pending.try_claim()) {
                return Err(direct_turn_start_cancelled_error().into());
            }
            tracing::info!(target: "codex_task_observation", %thread_id, turn_id = %original,
                has_client_user_message_id = params.client_user_message_id.is_some(),
                "turn/start repeats the in-flight start; attached to its turn");
            return self.replay_turn_start_with_alias(
                &request_id,
                thread_id,
                thread.as_ref(),
                original,
                params.client_user_message_id.as_deref().zip(submission_fingerprint.as_deref()),
            )
                .await
                .map_err(QueuedTurnStartError::OutcomeUnknown);
        }
        // A finalizing turn is no longer steerable, but still fences its writes.
        // Wait for that owner rather than bouncing the client between a rejected
        // steer and a rejected start using the listener's lagging projection.
        let finalized_turn_id = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                return Err(invalid_request("turn start was cancelled by startup interrupt").into());
            }
            result = thread.wait_for_turn_finalization(TURN_START_FINALIZATION_WAIT_TIMEOUT) => result,
        }
        .map_err(|pending| {
            self.track_error_response(&request_id, /*error_type*/ None);
            let mut error = internal_error(format!(
                "timed out waiting for turn {}; terminal persistence is not confirmed. No new turn was started; retry after the turn settles",
                pending.turn_id,
            ));
            error.data = Some(serde_json::json!({
                "reason": TurnStartReason::TurnFinalizationPending,
                "turnId": pending.turn_id,
            }));
            error
        })?;
        let active_turn_id = thread.active_turn_id().await;
        validate_turn_start_target(active_turn_id.as_deref()).inspect_err(|_| {
            tracing::info!(target: "codex_task_observation", %thread_id, ?active_turn_id, queued,
                has_client_user_message_id = params.client_user_message_id.is_some(),
                "turn/start rejected: thread has an active turn");
            self.track_error_response(&request_id, /*error_type*/ None);
        })?;
        // Core can release interaction before the listener consumes its terminal
        // event. Retire only a claim proven terminal, never a pending preparation.
        if let Some(previous) = self
            .thread_state_manager
            .pending_turn_start_id(thread_id)
            .await
            && (finalized_turn_id.as_deref() == Some(previous.as_str())
                || thread
                    .turn_terminal_event(&previous)
                    .await
                    .map_err(|error| {
                        internal_error(format!("failed to reconcile previous turn: {error}"))
                    })?
                    .is_some())
        {
            self.thread_state_manager
                .release_turn_start(thread_id, &previous)
                .await;
        }
        let turn_id = reserved_turn_id.unwrap_or_else(|| thread.reserve_turn_id());
        // Direct intake accepts responsibility before configuration/preparation
        // or execution admission can wait. Rejections remain censored attempts.
        // Queued work already has a durable, idempotent acceptance identity.
        if !queued {
            observe_task_boundary(
                thread_id,
                &turn_id,
                Some(&turn_id),
                "direct_accepted",
                task_wall_time_ms(),
                Some(
                    received_at
                        .elapsed()
                        .as_millis()
                        .try_into()
                        .unwrap_or(u64::MAX),
                ),
            );
        }
        let (task_fingerprint, request_identity) =
            match Self::turn_task_fingerprint(&params, thread.as_ref(), &additional_context).await {
                Some((task, request)) => (Some(task), (!queued).then_some(request)),
                None => (None, None),
            };

        // Match only a standalone, directly submitted command. Replay identities
        // above continue to refer to the original request, not the resolved path.
        let project = if !queued
            && params.output_schema.is_none()
            && let [V2UserInput::Text { text, text_elements }] = params.input.as_slice()
            && text_elements.is_empty()
            && let Some(argument) = text.trim().strip_prefix("/project")
            && (argument.is_empty() || argument.starts_with(' '))
            && !argument.contains(['\r', '\n'])
            && self.outgoing.connection_is_remote_control(request_id.connection_id).await
        {
            Some(remote_project_folder(argument).await?)
        } else {
            None
        };
        let (cwd, runtime_workspace_roots) = match &project {
            Some(folder) => (Some(folder.clone()), Some(vec![folder.clone()])),
            None => (resolve_request_cwd(params.cwd)?, params.runtime_workspace_roots),
        };

        // Map v2 input items to core input items.
        let mapped_items: Vec<CoreInputItem> = params
            .input
            .into_iter()
            .map(V2UserInput::into_core)
            .collect();
        let client_user_message_id = params.client_user_message_id;
        let mut thread_settings = self
            .build_thread_settings_overrides(
                thread.as_ref(),
                ThreadSettingsBuildParams {
                    cwd,
                    runtime_workspace_roots,
                    approval_policy: params.approval_policy,
                    permissions: params.permissions,
                    model: params.model,
                    service_tier: params.service_tier,
                    effort: params.effort,
                    summary: params.summary,
                    personality: params.personality,
                },
            )
            .await?;
        thread_settings.open_remote_project = project.is_some();

        // Start the turn by submitting the user input. Return its submission id as turn_id.
        let turn_op = Op::UserInput {
            items: mapped_items,
            final_output_json_schema: params.output_schema,
            allow_no_prose: params.allow_no_prose.unwrap_or(false),
            responsesapi_client_metadata: params.responsesapi_client_metadata,
            additional_context,
            thread_settings,
        };

        // The RPC handler is cancelled on disconnect. Own admission through core
        // submission together so a dropped caller cannot strand a claimed turn.
        // Reuse the thread lifecycle tracker so shutdown drains this work too.
        let processor = self.clone();
        let submission_thread = Arc::clone(&thread);
        let submission_turn_id = turn_id.clone();
        let requested_turn_id = turn_id.clone();
        let replay_alias = client_user_message_id.clone().zip(submission_fingerprint.clone());
        let submission_request_id = request_id.clone();
        let turn_id = self.background_tasks
            .spawn(
                async move {
                    let thread = submission_thread;
                    let turn_id = submission_turn_id;
                    let request_id = submission_request_id;
                    if cancellation.is_cancelled() {
                        return Err(invalid_request("turn start was cancelled by startup interrupt").into());
                    }
                    // Admission must precede connection capability mutations. Duplicate or overloaded turns
                    // are rejected without changing shared thread or MCP state, and a failed capability update
                    // releases the claim so the request can be retried.
                    let admission = claim_turn_start_before_connection_updates(
                        (&processor.thread_state_manager, &processor.background_tasks),
                        task_fingerprint.as_deref(),
                        (thread_id, &turn_id),
                        client_user_message_id.as_deref().zip(submission_fingerprint.as_deref()),
                        request_identity.as_deref(),
                        pending_direct.as_deref(),
                        || async {
                            set_app_server_client_info(
                                thread.as_ref(),
                                app_server_client_name,
                                app_server_client_version,
                            )
                            .await?;
                            thread
                                .set_openai_form_elicitation_support(
                                    supports_openai_form_elicitation,
                                )
                                .await
                                .map_err(|err| {
                                    internal_error(format!(
                                        "failed to update OpenAI form elicitation support: {err}"
                                    ))
                                })?;
                            Ok(())
                        },
                    )
                    .await
                    .inspect_err(|_| {
                        processor.track_error_response(&request_id, /*error_type*/ None);
                    })?;
                    let mut preparation = match admission {
                        TurnStartAdmission::Replay(original) => return Ok(original),
                        TurnStartAdmission::Claimed(preparation) => preparation,
                    };
                    if let (Some(client_id), Some(fingerprint)) = (&client_user_message_id, &submission_fingerprint) {
                        let original = match thread.reserve_start_input_receipt(client_id, fingerprint, &turn_id).await {
                            Ok(original) => original,
                            Err(error) => {
                                preparation.disarm();
                                return Err(release_turn_start_after_submission_error(
                                    &processor.thread_state_manager, thread_id, &turn_id, error,
                                ).await.into());
                            }
                        };
                        if original != turn_id {
                            preparation.disarm();
                            processor.thread_state_manager.release_turn_start(thread_id, &turn_id).await;
                            return Ok(original);
                        }
                    }
                    let turn_origin_tracker = {
                        let thread_state =
                            processor.thread_state_manager.thread_state(thread_id).await;
                        thread_state.lock().await.turn_origin_tracker()
                    };
                    let origin_reservation =
                        turn_origin_tracker.reserve(turn_id.clone(), request_id.connection_id);
                    observe_task_boundary(
                        thread_id,
                        &turn_id,
                        Some(&turn_id),
                        "execution_admitted",
                        task_wall_time_ms(),
                        Some(
                            received_at
                                .elapsed()
                                .as_millis()
                                .try_into()
                                .unwrap_or(u64::MAX),
                        ),
                    );
                    let request_trace_context = processor.outgoing.request_trace_context(&request_id).await;
                    // From this point core may own input even if its acknowledgement
                    // is lost. Never let panic cleanup release an uncertain execution.
                    preparation.disarm();
                    if let Err(err) = thread
                        .submit_user_input_with_reserved_turn_id_and_cancellation(
                            turn_id.clone(),
                            turn_op,
                            request_trace_context,
                            client_user_message_id,
                            cancellation,
                        )
                        .await
                    {
                        let error = release_turn_start_after_submission_error(
                            &processor.thread_state_manager,
                            thread_id,
                            &turn_id,
                            err,
                        )
                        .await;
                        processor.track_error_response(&request_id, /*error_type*/ None);
                        return Err(QueuedTurnStartError::OutcomeUnknown(uncertain_submission(error, Some(&turn_id))));
                    }
                    origin_reservation.commit();
                    observe_task_boundary(
                        thread_id,
                        &turn_id,
                        Some(&turn_id),
                        "core_submission_acknowledged",
                        task_wall_time_ms(),
                        Some(
                            received_at
                                .elapsed()
                                .as_millis()
                                .try_into()
                                .unwrap_or(u64::MAX),
                        ),
                    );
                    processor.thread_state_manager.turn_start_answered(thread_id, &turn_id).await;
                    Ok::<String, QueuedTurnStartError>(turn_id)
                }
                .instrument(tracing::Span::current()),
            )
            .await
            .map_err(|error| {
                // Preparation-only claims have an owned drop cleanup. Once
                // submission begins, a lost acknowledgement is not proof that
                // core rejected input; preserve its admission fence and identity.
                let rpc = internal_error(format!("turn submission task failed; execution outcome may be unknown: {error}"));
                QueuedTurnStartError::OutcomeUnknown(uncertain_submission(rpc, Some(&requested_turn_id)))
            })??;

        if turn_id != requested_turn_id {
            return self.replay_turn_start_with_alias(
                &request_id,
                thread_id,
                thread.as_ref(),
                turn_id,
                replay_alias.as_ref().map(|(client_id, fingerprint)| (client_id.as_str(), fingerprint.as_str())),
            )
                .await
                .map_err(QueuedTurnStartError::OutcomeUnknown);
        }

        self.outgoing
            .record_turn_start_scope(&request_id, thread_id, &turn_id)
            .await;
        let turn = Turn {
            id: turn_id,
            items: vec![],
            items_view: TurnItemsView::NotLoaded,
            error: None,
            status: TurnStatus::InProgress,
            started_at: None,
            completed_at: None,
            duration_ms: None,
            timing: None,
            surfaced_result: None,
        };

        Ok(TurnStartResponse { turn })
    }
}
