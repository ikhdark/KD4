//! Starting a turn, including what an uncertain submission means.

mod admission;
mod closing_turn;
mod fingerprint;
mod join;
mod replay;

use super::ThreadSettingsBuildParams;
use super::TurnRequestProcessor;
use super::input::map_additional_context;
use super::input::validate_user_input_image_urls;
use super::observe_task_boundary;
use super::settings::remote_project_folder;
use super::task_wall_time_ms;
use codex_app_server_protocol_projection::turn_start_acknowledgment;
use codex_protocol::ThreadId;
use codex_protocol::protocol::AdditionalContextEntry as CoreAdditionalContextEntry;
use crate::request_processors::AnalyticsJsonRpcError;
use crate::request_processors::Arc;
use crate::request_processors::CancellationToken;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::CodexErr;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::CoreInputItem;
use crate::request_processors::InputError;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Op;
use crate::request_processors::Result;
use crate::request_processors::ThreadStateManager;
use crate::request_processors::TurnStartParams;
use crate::request_processors::TurnStartResponse;
use crate::request_processors::V2UserInput;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::resolve_request_cwd;
use crate::request_processors::thread_access::set_app_server_client_info;
use crate::thread_state::DirectTurnStartRegistration;
use crate::thread_state::PendingDirectTurnStart;
use closing_turn::CloseWait;
pub(super) use closing_turn::HeldTurnStarts;
pub(in crate::request_processors) use closing_turn::MAX_CLOSE_WAIT;
pub(in crate::request_processors) use closing_turn::server_restarting;
use indexmap::IndexMap;
use tracing::Instrument;
use admission::PreviousTurn;
use admission::TurnStartAdmission;
use admission::active_turn_in_progress_error;
use admission::claim_turn_start_before_connection_updates;
use admission::direct_turn_start_cancelled_error;
use codex_core::TURN_START_ID_NEEDS_INPUT;
use codex_core::TURN_START_ID_REUSED;

const TURN_START_CANCELLED: &str = "turn start was cancelled by startup interrupt";

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
enum TurnStartReason {
    ActiveTurnInProgress,
    TurnStartCancelled,
    SubmissionOutcomeUnknown,
    TurnFinalizationPending,
}

/// A turn/start that a client sent directly, with everything its admission needs.
struct DirectStart {
    request_id: ConnectionRequestId,
    params: TurnStartParams,
    client_info: (Option<String>, Option<String>),
    supports_openai_form_elicitation: bool,
    cancellation: Option<CancellationToken>,
    direct_start: DirectTurnStartRegistration,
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

/// Whether a start that failed this way needs nothing from the user: the turn
/// that is in its way starts the queue when it ends, and recovery settles a
/// start with an unknown outcome.
pub(in crate::request_processors) fn start_settles_by_itself(error: &JSONRPCErrorError) -> bool {
    error.data.as_ref().is_some_and(|data| {
        [TurnStartReason::ActiveTurnInProgress, TurnStartReason::SubmissionOutcomeUnknown]
            .iter()
            .any(|reason| data["reason"] == serde_json::json!(reason))
    })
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
        params: TurnStartParams,
        client_info: (Option<String>, Option<String>),
        supports_openai_form_elicitation: bool,
        cancellation: Option<CancellationToken>,
        direct_start: DirectTurnStartRegistration,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.start_in_order(DirectStart {
            request_id,
            params,
            client_info,
            supports_openai_form_elicitation,
            cancellation,
            direct_start,
        })
        .await
    }

    async fn run_direct_start(
        &self,
        start: DirectStart,
        close_wait: CloseWait,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let DirectStart {
            request_id,
            mut params,
            client_info,
            supports_openai_form_elicitation,
            cancellation,
            direct_start,
        } = start;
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
                    client_info,
                    supports_openai_form_elicitation,
                    /*reserved_turn_id*/ None,
                    cancellation,
                    Some(Arc::clone(&direct_start.pending)),
                    close_wait,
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
            CloseWait::queued(),
        )
        .await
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
        close_wait: CloseWait,
    ) -> Result<TurnStartResponse, QueuedTurnStartError> {
        let cancellation = match cancellation {
            Some(token) => token,
            None => self.turn_start_cancellation(&params.thread_id).await?,
        };
        if cancellation.is_cancelled() {
            return Err(invalid_request(TURN_START_CANCELLED).into());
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
                .map_err(|()| invalid_request(TURN_START_ID_REUSED))?
        {
            if pending_direct.as_ref().is_some_and(|pending| !pending.try_claim()) {
                return Err(direct_turn_start_cancelled_error().into());
            }
            return self.replay_turn_start(&request_id, thread_id, thread.as_ref(), original)
                .await
                .map_err(QueuedTurnStartError::OutcomeUnknown);
        }
        // Reconcile existing keys first. A fresh keyed submission needs a
        // user item to complete its durable receipt; context alone has none.
        if params.client_user_message_id.is_some() && params.input.is_empty() {
            return Err(invalid_request(TURN_START_ID_NEEDS_INPUT).into());
        }
        let queued = reserved_turn_id.is_some();
        // A client that stopped waiting for a slow start sends the same request
        // again under a new clientUserMessageId. Attach it to the turn it
        // repeats: rejecting it reports a failure for input that is running.
        let request_identity = if queued { None }
            else { fingerprint::request_identity(&params, &additional_context) };
        if let Some(identity) = &request_identity
            && let Some(original) = self.thread_state_manager.resent_turn_start(thread_id, identity).await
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
        let previous = self
            .settle_previous_turn(&cancellation, thread_id, &thread, queued, &close_wait)
            .await
            .inspect_err(|error| {
                self.track_error_response(&request_id, /*error_type*/ None);
                tracing::warn!(target: "codex_task_observation", %thread_id, queued, error = %error.message,
                    waited_ms = received_at.elapsed().as_millis() as u64,
                    "turn/start refused while it waited for the previous turn");
            })?;
        if matches!(previous, PreviousTurn::Closed) {
            let thread_state = self.thread_state_manager.thread_state(thread_id).await;
            crate::external_config_edits::take_over_external_edits(
                &self.thread_manager,
                &self.config_manager,
                &thread_state,
                thread_id,
                &thread,
            )
            .await;
        }
        let turn_id = reserved_turn_id.unwrap_or_else(|| thread.reserve_turn_id());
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
        // A running turn takes a message, but not an output schema or another folder.
        let can_join = !queued
            && project.is_none()
            && params.output_schema.is_none()
            && !params.input.is_empty();
        match &previous {
            PreviousTurn::Running(active) if !can_join => {
                tracing::info!(target: "codex_task_observation", %thread_id, active_turn_id = %active, queued,
                    has_client_user_message_id = params.client_user_message_id.is_some(),
                    "turn/start rejected: thread has an active turn");
                self.track_error_response(&request_id, /*error_type*/ None);
                return Err(active_turn_in_progress_error(active).into());
            }
            // Direct intake accepts responsibility before configuration/preparation
            // or execution admission can wait. Rejections remain censored attempts.
            // Queued work already has a durable, idempotent acceptance identity.
            PreviousTurn::Closed if !queued => observe_task_boundary(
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
            ),
            _ => {}
        }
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
                        return Err(invalid_request(TURN_START_CANCELLED).into());
                    }
                    let mut previous = previous;
                    let mut pending_direct = pending_direct;
                    let mut preparation = loop {
                        let occupied_by = match previous {
                            PreviousTurn::Running(active) => {
                                if !can_join {
                                    return Err(active_turn_in_progress_error(&active).into());
                                }
                                if pending_direct.take().is_some_and(|pending| !pending.try_claim()) {
                                    return Err(direct_turn_start_cancelled_error().into());
                                }
                                if processor
                                    .join_running_turn(&request_id, &thread, &active, client_user_message_id.clone(), &turn_op)
                                    .await?
                                {
                                    tracing::info!(target: "codex_task_observation", %thread_id, turn_id = %active,
                                        "turn/start joined the running turn");
                                    if let Some(identity) = request_identity {
                                        processor.thread_state_manager
                                            .note_joined_turn_start(thread_id, identity, &active).await;
                                    }
                                    return Ok(active);
                                }
                                active
                            }
                            PreviousTurn::Closed => {
                                // Admission must precede connection capability mutations. Duplicate or overloaded turns
                                // are rejected without changing shared thread or MCP state, and a failed capability update
                                // releases the claim so the request can be retried.
                                let admission = claim_turn_start_before_connection_updates(
                                    (&processor.thread_state_manager, &processor.background_tasks),
                                    (thread_id, &turn_id),
                                    client_user_message_id.as_deref().zip(submission_fingerprint.as_deref()),
                                    request_identity.as_deref(),
                                    pending_direct.as_deref(),
                                    || async {
                                        set_app_server_client_info(
                                            thread.as_ref(),
                                            app_server_client_name.clone(),
                                            app_server_client_version.clone(),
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
                                match admission {
                                    TurnStartAdmission::Replay(original) => return Ok(original),
                                    TurnStartAdmission::Claimed(preparation) => break preparation,
                                    TurnStartAdmission::Occupied(active) if queued => {
                                        return Err(active_turn_in_progress_error(&active).into());
                                    }
                                    TurnStartAdmission::Occupied(active) => active,
                                }
                            }
                        };
                        // The start that lost its caller also lost its cancellation owner.
                        if pending_direct.as_ref().is_some_and(|pending| pending.is_cancelled()) {
                            return Err(direct_turn_start_cancelled_error().into());
                        }
                        processor.wait_for_predecessor(&cancellation, &close_wait, &occupied_by).await?;
                        previous = processor
                            .settle_previous_turn(&cancellation, thread_id, &thread, queued, &close_wait)
                            .await?;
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
        Ok(TurnStartResponse {
            turn: turn_start_acknowledgment(turn_id),
        })
    }

}
