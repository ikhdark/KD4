//! One physical sampling attempt, from admission through ordered stream settlement.

use super::answer_delivery::final_message_candidate_from_output;
use super::answer_delivery::update_final_message_candidate;

use super::assistant_stream::append_partial_reasoning_text;
use super::assistant_stream::apply_partial_agent_message_delta;
use super::assistant_stream::emit_streamed_assistant_text_delta;

use super::prepared_prompt::ProviderReadOffers;

use super::ordered_tool_delivery::drain_in_flight_with_buffer;
use super::ordered_tool_delivery::hold_sampling_readiness_for_ordered_prefix;
use super::ordered_tool_delivery::reconcile_turn_progress;
use super::ordered_tool_delivery::record_sampling_timer_reconciliation;
use super::ordered_tool_delivery::start_eager_tool_future;
use super::prepared_prompt::PreparedPromptAdmission;
use super::prepared_prompt::choose_provider_read_prompt;
use super::prepared_prompt::prepared_prompt_admission;

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::Ordering;

use codex_async_utils::OrCancelExt;
use codex_protocol::ResponseItemId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AgentMessageContentDeltaEvent;
use codex_protocol::protocol::AgentReasoningSectionBreakEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::NextSampleBlockReason;
use codex_protocol::protocol::ReasoningContentDeltaEvent;
use codex_protocol::protocol::ReasoningRawContentDeltaEvent;
use codex_protocol::protocol::SafetyBufferingEvent;
use codex_protocol::protocol::SamplingBoundaryItem;
use codex_protocol::protocol::ToolLifecycleTimerWait;
use codex_protocol::protocol::ToolLifecycleWakeReason;
use codex_protocol::protocol::TurnDiffEvent;
use codex_protocol::protocol::WarningEvent;
use futures::future::BoxFuture;
use futures::prelude::*;
use futures::stream::FuturesOrdered;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::field;
use tracing::info;
use tracing::trace;
use tracing::trace_span;

use crate::client::AttemptPreparedCallback;
use crate::client::ModelClientSession;
use crate::client::StartupPrewarmClaim;
use crate::client_common::Prompt;
use crate::client_common::ResponseEvent;
use crate::feedback_tags;
use crate::invariants::error_or_panic;
use crate::responses_metadata::CodexResponsesMetadata;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::SamplingRequestSettledState;
use crate::session_startup_prewarm::SessionStartupPrewarmResolution;
use crate::state::SamplingAdmission;
use crate::state::TerminalWakeResult;
use crate::stream_events_utils::FinalizedAssistantOutput;
use crate::stream_events_utils::HandleOutputCtx;
use crate::stream_events_utils::InFlightToolResult;
use crate::stream_events_utils::OrderedResponseItemRecorder;
use crate::stream_events_utils::TurnItemContributorPolicy;
use crate::stream_events_utils::handle_non_tool_response_item;
use crate::stream_events_utils::handle_output_item_done;
use crate::stream_events_utils::raw_assistant_output_text_from_item;
use crate::tool_history::ModelGenerationId;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::parallel::ToolCallRuntime;
use crate::turn_timing::TurnLocalPhase;
use crate::turn_timing::TurnTimingGuard;
use crate::turn_timing::TurnTimingState;
use crate::turn_timing::record_turn_ttft_metric;

use super::AdmissionRefusedProjection;
use super::SamplingRequestResult;
use super::persist_sampling_prefix_before_dispatch;
use super::service_tier_for_sampling;
use super::terminal_read_delivery;

#[derive(Default)]
pub(super) struct SamplingAttemptProgress {
    pub(super) accepted_output: bool,
    pub(super) response_id: Option<String>,
    pub(super) provider_action_possible: bool,
    pub(super) continued_after_interruption: bool,
    pub(super) retry_source: Option<codex_model_client::client_common::ResponseAttemptIdentity>,
}

impl SamplingAttemptProgress {
    pub(super) fn requires_authoritative_retry_input(&self) -> bool {
        self.accepted_output
    }
}

#[derive(Debug)]
struct UnsettledSamplingRequestResult {
    needs_follow_up: bool,
    generation_cache_warm: bool,
    last_agent_message: Option<String>,
    assistant_output: Option<FinalizedAssistantOutput>,
    tool_result_continuation: bool,
    server_end_turn_false: bool,
}

impl UnsettledSamplingRequestResult {
    fn continuation(tool_result_continuation: bool) -> Self {
        Self {
            needs_follow_up: true,
            generation_cache_warm: false,
            last_agent_message: None,
            assistant_output: None,
            tool_result_continuation,
            server_end_turn_false: false,
        }
    }
}


struct SamplingGateWaiterGuard {
    turn_timing_state: Arc<TurnTimingState>,
}

impl SamplingGateWaiterGuard {
    fn new(turn_timing_state: Arc<TurnTimingState>) -> Self {
        turn_timing_state.adjust_sampling_gate_waiters(1);
        Self { turn_timing_state }
    }
}

impl Drop for SamplingGateWaiterGuard {
    fn drop(&mut self) {
        self.turn_timing_state.adjust_sampling_gate_waiters(-1);
    }
}

fn assign_missing_streamed_response_item_id(
    item: &mut ResponseItem,
    active_item: Option<&TurnItem>,
) {
    if item.id().is_some_and(|id| !id.is_empty()) {
        return;
    }

    let active_item_id = active_item
        .map(|item| ResponseItemId::from_server(item.id()))
        .filter(|item_id| !item_id.is_empty());
    item.set_id(active_item_id);
    Session::assign_missing_response_item_id(item);
}

/// Admit immutable prepared inputs, including their eligible full-reseed representations.
async fn admit_prepared_prompt(
    sess: &Session,
    turn: &TurnContext,
    prompt: &Prompt,
    computed_admission: Option<PreparedPromptAdmission>,
    terminal_read_projection: bool,
) -> CodexResult<()> {
    if !turn.model_info
        .input_modalities
        .contains(&codex_protocol::openai_models::InputModality::Image)
    {
        let image_count = crate::image_preparation::image_input_count(&prompt.input);
        if image_count != 0 {
            return Err(CodexErr::Fatal(format!(
                "Model {} cannot receive the {image_count} required image attachment(s). Select an image-capable model before continuing.",
                turn.model_info.slug,
            )));
        }
    }
    let admission = match computed_admission {
        Some(admission) => admission,
        None => prepared_prompt_admission(sess, turn, prompt).await,
    };
    if !admission.fits {
        // The turn relieves this projection instead of treating the refusal as
        // a provider overflow.
        if terminal_read_projection {
            info!(target: "codex_core::session::turn",
                cause = "projected_prompt_exceeds_window",
                prompt_budget_verdict = "exceeded",
                recovery_route = "context_relief",
                "terminal read prompt refused by full-window admission",
            );
        }
        let requires_compaction = terminal_read_projection || (prompt.tool_calls_disabled
            && turn.extension_data.get::<ProviderReadOffers>().is_some_and(|offers| {
                [
                    &prompt.input,
                    &prompt.stable_context_fallback_input,
                    &prompt.tool_history_fallback_input,
                    &prompt.stable_context_tool_history_fallback_input,
                ]
                .into_iter()
                .any(|input| offers.applies_to(input))
            }));
        turn.extension_data.insert(AdmissionRefusedProjection {
            pressure: admission.local,
            requires_compaction,
        });
        return Err(CodexErr::ContextWindowExceeded);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_run_sampling_request<'a>(
    tool_runtime: ToolCallRuntime,
    sess: Arc<Session>,
    turn_context: Arc<TurnContext>,
    turn_store: Arc<codex_extension_api::ExtensionData>,
    client_session: &'a mut ModelClientSession,
    responses_metadata: &'a CodexResponsesMetadata,
    turn_diff_tracker: SharedTurnDiffTracker,
    prompt: &'a Prompt,
    generation_id: &'a ModelGenerationId,
    prepared_history: crate::context_manager::SamplingHistoryExtent,
    omitted_restored_user_images: bool,
    preparation_timing_guard: &'a mut Option<TurnTimingGuard>,
    pending_tool_manifest: Arc<Mutex<Option<codex_protocol::protocol::ToolManifestItem>>>,
    authoring_epoch: u64,
    cancellation_token: CancellationToken,
    accepted_tool_items: &'a mut HashMap<ResponseItemId, ResponseItem>,
    allow_interruption_continuation: bool,
    attempt_progress: &'a mut SamplingAttemptProgress,
) -> impl std::future::Future<Output = CodexResult<SamplingRequestResult>> + 'a {
    Box::pin(async move {
        // A physical retry can reuse a request prepared before a partial
        // response appended history. Do not attach usage to that newer prefix.
        let generation_history_start = sess.state.lock().await.history.sampling_history_extent();
        let sent_history = (generation_history_start == prepared_history).then_some(prepared_history);
        let mut active_without_pending_passes = 0_u8;
        let next_sample_reason =
            hold_sampling_readiness_for_ordered_prefix(reconcile_turn_progress(
                &turn_context.turn_timing_state,
                0,
                &mut active_without_pending_passes,
            ));
        turn_context
            .turn_timing_state
            .record_next_sample_block_reason_async(next_sample_reason).await;
        trace!(target: "codex_core::session::turn", ?next_sample_reason, "sampling admission reconciliation");
        if !sess.has_reference_context_item().await {
            client_session.invalidate_provider_history_inheritance(
                "realized context baseline is unknown before sampling",
            );
        }
        let terminal = {
            let active_turn = sess.active_turn.lock().await;
            active_turn
                .as_ref()
                .and_then(|active| active.terminal.as_ref())
                .filter(|terminal| terminal.turn_id() == turn_context.sub_id)
                .cloned()
                .ok_or(CodexErr::TurnAborted)?
        };
        let admission = terminal.sampling_admission();
        if matches!(admission, SamplingAdmission::Closed) {
            return Err(CodexErr::TurnAborted);
        }
        if let SamplingAdmission::Fenced(expected_generation) = admission {
            turn_context
                .turn_timing_state
                .record_next_sample_block_reason_async(NextSampleBlockReason::WaitingForGate).await;
            let wait_started_at_ms = turn_context.turn_timing_state.monotonic_offset_ms();
            let _sampling_waiter =
                SamplingGateWaiterGuard::new(Arc::clone(&turn_context.turn_timing_state));
            let wake = turn_context.turn_timing_state.observe_wait(
                "sampling", "sampling:interrupt-resolution",
                codex_protocol::timing::TurnTimingBlockingCategory::DependencyWait,
                terminal.wait_for_interrupt_resolution(&expected_generation),
            ).await;
            let wait_finished_at_ms = turn_context.turn_timing_state.monotonic_offset_ms();
            record_sampling_timer_reconciliation(
                &turn_context.turn_timing_state,
                ToolLifecycleTimerWait {
                    wait_kind: "sampling_interrupt_resolution".to_string(),
                    requested_timeout_ms: None,
                    effective_timeout_ms: Some(
                        wait_finished_at_ms.saturating_sub(wait_started_at_ms),
                    ),
                    deadline_at_ms: None,
                    wake_reason: if wake != TerminalWakeResult::Stale {
                        ToolLifecycleWakeReason::Completed
                    } else {
                        ToolLifecycleWakeReason::Retry
                    },
                    sequence: 0,
                },
                &mut active_without_pending_passes,
                "sampling interrupt resolution",
            )
            .await;
            if wake == TerminalWakeResult::PersistenceFailed {
                return Err(CodexErr::Fatal(
                    "interrupted request_user_input output was not durably persisted".to_string(),
                ));
            }
            return Err(CodexErr::TurnAborted);
        }
        let (read_prompt, computed_admission, terminal_read_projection) = if prompt.tool_calls_disabled {
            let projection = tokio::select! {
                biased;
                () = cancellation_token.cancelled() => return Err(CodexErr::TurnAborted),
                result = terminal_read_delivery::project(&sess, &turn_context, prompt) => result,
            };
            match projection {
                Ok(Some(mut projected)) => {
                    let mut admission = prepared_prompt_admission(&sess, &turn_context, &projected).await;
                    if !admission.fits {
                        // Preserve the normal cached schema prefix when it fits. On
                        // this recovery-only fallback the catalog is inert: make
                        // room for the required data, then admit the actual prompt.
                        projected.tools = Arc::new(crate::client_common::ToolSchemaArtifact::default());
                        projected.digests.tools = None;
                        admission = prepared_prompt_admission(&sess, &turn_context, &projected).await;
                    }
                    (Some(projected), Some(admission), true)
                }
                Ok(None) => (None, None, false),
                Err(error) => {
                    // A snapshot/selector limit is not a verdict on the model's
                    // window. Only a complete projection can reach its admission.
                    info!(target: "codex_core::session::turn",
                        cause = error.code(),
                        prompt_budget_verdict = "not_evaluated",
                        recovery_route = "stop_before_dispatch",
                        "terminal read recovery refused",
                    );
                    return Err(CodexErr::RequestBuild(error.message));
                }
            }
        } else {
            let (projected, admission) = choose_provider_read_prompt(&sess, &turn_context, prompt).await;
            (projected, admission, false)
        };
        let prompt = read_prompt.as_ref().unwrap_or(prompt);
        admit_prepared_prompt(
            &sess, &turn_context, prompt, computed_admission, terminal_read_projection,
        ).await?;
        if omitted_restored_user_images {
            #[derive(Default)]
            struct RestoredImageNoticeSent(std::sync::atomic::AtomicBool);

            let notice = turn_context.extension_data.get_or_init(RestoredImageNoticeSent::default);
            if !notice.0.swap(true, std::sync::atomic::Ordering::Relaxed) {
                sess.send_event(&turn_context, EventMsg::Warning(WarningEvent {
                    message: "Restored images were omitted from this request because the selected model only accepts text. The images remain in the conversation. Switch to an image-capable model to use them.".to_string(),
                })).await;
            }
        }
        let request_effort = sess.request_reasoning_effort(&turn_context).await;
        let service_tier = service_tier_for_sampling(&sess, &turn_context).await;
        feedback_tags!(
            model = turn_context.model_info.slug.clone(),
            approval_policy = turn_context.approval_policy.value(),
            sandbox_policy = &turn_context.sandbox_policy(),
            effort = request_effort,
            auth_mode = sess.services.auth_manager.auth_mode(),
            features = sess.features.enabled_features(),
        );
        let sampling_timing_guard = turn_context.turn_timing_state.begin_sampling();
        client_session.set_turn_timing(Arc::clone(&turn_context.turn_timing_state));
        client_session.set_startup_timing(Arc::clone(&sess.startup_timing));
        if let Some(startup_prewarm) = sess.take_session_startup_prewarm().await {
            let claim_started_at = std::time::Instant::now();
            let startup_wait = turn_context
                .turn_timing_state
                .begin_startup_prewarm_wait_outside_preparation(preparation_timing_guard);
            let resolution = startup_prewarm
                .resolve(
                    &turn_context.session_telemetry,
                    &sess.startup_timing,
                    &cancellation_token,
                )
                .await;
            drop(startup_wait);
            let (timing_status, claim_status) = match resolution {
                SessionStartupPrewarmResolution::Cancelled => return Err(CodexErr::TurnAborted),
                SessionStartupPrewarmResolution::Ready(prewarmed_session) => {
                    turn_context
                        .turn_timing_state
                        .record_ready_startup_prewarm();
                    let claim = client_session
                        .claim_startup_prewarm(
                            *prewarmed_session,
                            prompt,
                            &turn_context.model_info,
                            request_effort.clone(),
                            turn_context.reasoning_summary,
                            service_tier.clone(),
                            responses_metadata,
                        )
                        .await?;
                    match claim {
                        StartupPrewarmClaim::ResponseChain => {
                            ("prewarm_winner", "ready_compatible_reuse")
                        }
                        StartupPrewarmClaim::TransportOnly => {
                            ("prewarm_transport_winner", "ready_transport_reuse")
                        }
                        StartupPrewarmClaim::Rejected => {
                            ("stale_incompatible", "stale_incompatible")
                        }
                    }
                }
                SessionStartupPrewarmResolution::Unavailable {
                    status: "disabled", ..
                } => ("disabled", "disabled"),
                SessionStartupPrewarmResolution::Unavailable { .. } => {
                    ("ordinary_dispatch_winner", "ordinary_dispatch_winner")
                }
            };
            sess.startup_timing.record_prewarm_status(timing_status);
            turn_context.session_telemetry.record_startup_phase(
                "startup_prewarm_claim",
                claim_started_at.elapsed(),
                Some(claim_status),
            );
        }
        let model_request_timing_guard = turn_context.turn_timing_state.begin_model_request_wait();
        drop(preparation_timing_guard.take());
        let boundary_session = Arc::clone(&sess);
        let boundary_turn_context = Arc::clone(&turn_context);
        let boundary_request_effort = request_effort.clone();
        let boundary_cancellation_token = cancellation_token.clone();
        let boundary_turn_id = turn_context.sub_id.clone();
        let boundary_turn_timing = Arc::clone(&turn_context.turn_timing_state);
        let (mut boundary_runtime_identity, boundary_harness_build) =
            turn_context.runtime_identity().await;
        if let Some(manifest) = pending_tool_manifest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            boundary_runtime_identity.insert("tool_manifest_v1".to_string(), manifest.hash.clone());
        }
        let bound_context_attempts = Arc::new(Mutex::new(HashSet::new()));
        let boundary_bound_context_attempts = Arc::clone(&bound_context_attempts);
        let boundary_pending_tool_manifest = Arc::clone(&pending_tool_manifest);
        let attempt_prepared: AttemptPreparedCallback = Arc::new(move |identity| {
            let sess = Arc::clone(&boundary_session);
            // Retain the request's own coordinator after detach or successor install.
            let terminal = Arc::clone(&terminal);
            let turn_context = Arc::clone(&boundary_turn_context);
            let request_effort = boundary_request_effort.clone();
            let cancellation_token = boundary_cancellation_token.clone();
            let turn_id = boundary_turn_id.clone();
            let turn_timing_state = Arc::clone(&boundary_turn_timing);
            let runtime_identity = boundary_runtime_identity.clone();
            let harness_build = boundary_harness_build.clone();
            let bound_context_attempts = Arc::clone(&boundary_bound_context_attempts);
            let pending_tool_manifest = Arc::clone(&boundary_pending_tool_manifest);
            Box::pin(async move {
                turn_timing_state
                    .record_next_sample_block_reason_async(NextSampleBlockReason::WaitingForGate).await;
                let wait_started_at_ms = turn_timing_state.monotonic_offset_ms();
                let mut active_without_pending_passes = 0;
                let sampling_waiter =
                    SamplingGateWaiterGuard::new(Arc::clone(&turn_timing_state));
                let admission = match turn_timing_state.observe_wait(
                    "sampling", "resource:sampling-admission",
                    codex_protocol::timing::TurnTimingBlockingCategory::ResourceContention,
                    terminal.acquire_sampling_admission(),
                ).await {
                    SamplingAdmission::Allowed(admission) => admission,
                    SamplingAdmission::Closed => return Err(CodexErr::TurnAborted),
                    SamplingAdmission::Fenced(expected_generation) => {
                        let wake = turn_timing_state.observe_wait(
                            "sampling", "sampling:interrupt-resolution",
                            codex_protocol::timing::TurnTimingBlockingCategory::DependencyWait,
                            terminal.wait_for_interrupt_resolution(&expected_generation),
                        ).await;
                        let wait_finished_at_ms = turn_timing_state.monotonic_offset_ms();
                        record_sampling_timer_reconciliation(
                            &turn_timing_state,
                            ToolLifecycleTimerWait {
                                wait_kind: "sampling_gate_acquisition_and_resolution".to_string(),
                                requested_timeout_ms: None,
                                effective_timeout_ms: Some(
                                    wait_finished_at_ms.saturating_sub(wait_started_at_ms),
                                ),
                                deadline_at_ms: None,
                                wake_reason: if wake != TerminalWakeResult::Stale {
                                    ToolLifecycleWakeReason::Completed
                                } else {
                                    ToolLifecycleWakeReason::Retry
                                },
                                sequence: 0,
                            },
                            &mut active_without_pending_passes,
                            "sampling gate fenced",
                        )
                        .await;
                        return if wake == TerminalWakeResult::PersistenceFailed {
                            Err(CodexErr::Fatal(
                                "interrupted request_user_input output was not durably persisted"
                                    .to_string(),
                            ))
                        } else {
                            Err(CodexErr::TurnAborted)
                        };
                    }
                };
                drop(sampling_waiter);
                let wait_finished_at_ms = turn_timing_state.monotonic_offset_ms();
                record_sampling_timer_reconciliation(
                    &turn_timing_state,
                    ToolLifecycleTimerWait {
                        wait_kind: "sampling_gate_acquisition".to_string(),
                        requested_timeout_ms: None,
                        effective_timeout_ms: Some(
                            wait_finished_at_ms.saturating_sub(wait_started_at_ms),
                        ),
                        deadline_at_ms: None,
                        wake_reason: ToolLifecycleWakeReason::Completed,
                        sequence: 0,
                    },
                    &mut active_without_pending_passes,
                    "sampling gate acquired",
                )
                .await;
                let manifest = pending_tool_manifest
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                // Checkpointing, ordered persistence, and the rollout flush run on
                // the critical path before every provider dispatch. Attribute them to
                // the persistence phase rather than leaving them inside transport
                // readiness, where they were indistinguishable from connection setup.
                let persistence_guard =
                    turn_timing_state.begin_local_phase(TurnLocalPhase::Persistence);
                let mut timing_checkpoint = turn_timing_state.sampling_checkpoint();
                timing_checkpoint.runtime_identity = runtime_identity;
                timing_checkpoint.harness_build = harness_build;
                let (bound_context, unresolved_context) = sess
                    .bind_context_baseline_candidate(
                        &identity.sampling_request_id,
                        &identity.physical_attempt_id,
                    )
                    .await;
                persist_sampling_prefix_before_dispatch(
                    sess.as_ref(),
                    manifest,
                    SamplingBoundaryItem {
                        sampling_request_id: identity.sampling_request_id.clone(),
                        physical_attempt_id: identity.physical_attempt_id.clone(),
                        turn_id: Some(turn_id),
                        unresolved_context,
                        timing_checkpoint: Some(timing_checkpoint),
                    },
                )
                .await?;
                // Preserve the accepted sampling prefix before another provider
                // attempt, without joining tools still running in yielded cells.
                // Their all-commits barrier belongs to terminalization; requiring
                // quiescence here can starve sampling while background tools poll.
                sess.flush_rollout().await?;
                drop(persistence_guard);
                if turn_context.session_source.is_non_root_agent() {
                    // Recheck each physical attempt after transport preparation,
                    // sampling admission and persistence waits, not before the gate.
                    let environments = sess.services.turn_environments.snapshot().await;
                    let environment = crate::tools::handlers::wait_for_tool_environment(
                        &environments,
                        &cancellation_token,
                    )
                    .await
                    .map_err(|error| CodexErr::InvalidRequest(error.to_string()))?
                    .ok_or_else(|| {
                        CodexErr::InvalidRequest(
                            "worker generation requires its selected workspace".into(),
                        )
                    })?;
                    crate::client::validate_request_effort_for_model(
                        &turn_context.model_info,
                        request_effort.as_ref(),
                    )
                    .map_err(CodexErr::InvalidRequest)?;
                    crate::tools::handlers::backend_capabilities::effective_snapshot(
                        &environment,
                        environment.cwd(),
                        codex_file_system::FileSystemSandboxContext::default(),
                        crate::tools::handlers::backend_capabilities::turn_configuration(&turn_context)
                            .map_err(|error| CodexErr::InvalidRequest(error.to_string()))?,
                        codex_exec_server::CapabilityQuery::default(),
                        true,
                        &cancellation_token,
                    )
                    .await
                    .map_err(|error| CodexErr::InvalidRequest(error.to_string()))?;
                }
                if bound_context {
                    bound_context_attempts
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert((
                            identity.sampling_request_id.clone(),
                            identity.physical_attempt_id.clone(),
                        ));
                }
                turn_timing_state
                    .record_next_sample_block_reason_async(NextSampleBlockReason::ReadyToSample).await;
                // Preparation can await persistence and environment readiness
                // while terminalization independently claims this turn.
                if cancellation_token.is_cancelled()
                    || !matches!(terminal.sampling_admission(), SamplingAdmission::Allowed(()))
                {
                    return Err(CodexErr::TurnAborted);
                }
                Ok(Some(admission))
            })
        });
        // In-memory history already contains the accepted ordered mutations.
        // Surface writer failures here; terminalization owns the durability barrier.
        sess.check_tool_history_persistence()?;
        let steering = sess.input_queue.wait_for_user_intent_change(authoring_epoch);
        tokio::pin!(steering);
        let mut was_steered = false;
        let stream_open = {
            let request = Box::pin(client_session.stream_with_attempt_prepared(
                prompt,
                &turn_context.model_info,
                &turn_context.session_telemetry,
                request_effort.clone(),
                turn_context.reasoning_summary,
                service_tier,
                responses_metadata,
                Some(attempt_prepared),
            ))
            .instrument(trace_span!(target: "codex_core::session::turn", "stream_request"))
            .or_cancel(&cancellation_token);
            tokio::pin!(request);
            tokio::select! {
                biased;
                _ = &mut steering => {
                    was_steered = true;
                    None
                }
                result = &mut request => Some(result?),
            }
        };
        let mut stream = match stream_open {
            Some(Ok(stream)) => Some(stream),
            Some(Err(err)) => {
                attempt_progress.retry_source = client_session.take_stream_retry_source();
                return Err(err);
            }
            None => None,
        };
        let mut stream_retry_source = client_session.take_stream_retry_source();
        let mut stream_failure_source = None;
        let mut reconcile_interruption = false;
        let mut interruption_tool_identities_known = true;
        drop(model_request_timing_guard);
        let attempt_identity = stream
            .as_ref()
            .and_then(|stream| stream.attempt_identity().cloned());
        let prepared_attempt = stream
            .as_ref()
            .and_then(|stream| stream.prepared_attempt_identity().cloned());
        sess.bind_rate_limit_account(&turn_context, client_session.dispatched_account().cloned())
            .await;
        let mut in_flight: FuturesOrdered<BoxFuture<'static, InFlightToolResult>> =
            FuturesOrdered::new();
        let mut completed_in_flight = VecDeque::new();
        let response_item_recorder = OrderedResponseItemRecorder::new(attempt_identity.clone());
        let mut earlier_tool_calls_eligible = true;
        let mut needs_follow_up = false;
        let mut tool_result_continuation = false;
        let mut server_end_turn_false = false;
        let mut last_agent_message: Option<String> = None;
        let mut assistant_output = None;
        let mut final_message_candidate = None;
        let mut active_item: Option<TurnItem> = None;
        let mut context_baseline_committed = false;
        let mut should_emit_turn_diff = false;
        let mut should_emit_token_count = false;
        let mut completed_sampling_usage = None;
        let mut last_safety_buffering = None;
        let reasoning_effort = request_effort
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| "default".to_string());
        // S1: only a contributor that may rewrite assistant text forces buffering. Contributors
        // that just annotate non-text fields keep true streaming, and buffered items still replay
        // their finalized text as a delta before completion.
        let defer_streamed_turn_items_for_contributors = sess
            .services
            .extensions
            .turn_item_contributors()
            .iter()
            .any(|contributor| contributor.mutates_assistant_text());
        let mut active_item_is_streaming_to_client = false;
        let waiting_tool_cancellation_token = cancellation_token.child_token();
        let receiving_span = trace_span!(target: "codex_core::session::turn", "receiving_stream");
        let mut model_stream_processing_handoff: Option<TurnTimingGuard> = None;
        let mut outcome: CodexResult<UnsettledSamplingRequestResult> = loop {
            let Some(stream) = stream.as_mut() else {
                break Ok(UnsettledSamplingRequestResult::continuation(
                    tool_result_continuation,
                ));
            };
            let handle_responses = trace_span!(target: "codex_core::session::turn",
                parent: &receiving_span,
                "handle_responses",
                otel.name = field::Empty,
                tool_name = field::Empty,
                from = field::Empty,
                codex.request.reasoning_effort = %reasoning_effort,
                gen_ai.usage.input_tokens = field::Empty,
                gen_ai.usage.cache_read.input_tokens = field::Empty,
                gen_ai.usage.output_tokens = field::Empty,
                codex.usage.reasoning_output_tokens = field::Empty,
                codex.usage.total_tokens = field::Empty,
            );

            let model_stream_wait_timing_guard =
                turn_context.turn_timing_state.begin_model_stream_wait();
            // Close the previous event's processing only after this wait opens. A gap
            // between the two guards records an orchestration interval for every
            // streamed event, which fills the exact activity timeline within minutes.
            drop(model_stream_processing_handoff.take());
            let stream_event = tokio::select! {
                biased;
                _ = &mut steering => {
                    was_steered = true;
                    break Ok(UnsettledSamplingRequestResult::continuation(
                        tool_result_continuation,
                    ));
                }
                Some(completion) = in_flight.next(), if !in_flight.is_empty() => {
                    drop(model_stream_wait_timing_guard);
                    // Poll eager work while the provider is still streaming, but
                    // defer model-visible delivery until the response has closed.
                    // FuturesOrdered makes this buffer provider-call ordered.
                    completed_in_flight.push_back(completion);
                    continue;
                }
                event = stream
                    .next()
                    .instrument(trace_span!(target: "codex_core::session::turn", parent: &handle_responses, "receiving"))
                    .or_cancel(&cancellation_token) => event,
            };
            let event = match stream_event {
                Ok(event) => event,
                Err(codex_async_utils::CancelErr::Cancelled) => break Err(CodexErr::TurnAborted),
            };

            let event = match event {
                Some(Ok(event)) => event,
                Some(Err(err)) => {
                    drop(model_stream_wait_timing_guard);
                    if let Some(token_usage) = err.terminal_usage() {
                        turn_context
                            .turn_timing_state
                            .record_generation_token_usage(token_usage.as_ref());
                        if let Err(accounting_error) = sess
                            .record_failed_attempt_usage(&turn_context, token_usage.as_ref(), attempt_identity.as_ref())
                            .await
                        {
                            break Err(accounting_error);
                        }
                    }
                    // Decide from the original transport outcome, before losing the
                    // distinction between a provider terminal and a connection loss.
                    reconcile_interruption = allow_interruption_continuation
                        && interruption_tool_identities_known
                        && !attempt_progress.provider_action_possible
                        && client_session.request_may_have_been_dispatched()
                        && err.is_response_connection_interrupted()
                        && client_session.client_executed_tools_only();
                    stream_failure_source = stream_retry_source.take();
                    break Err(err.into_response_error());
                }
                None => {
                    break Err(CodexErr::Stream(
                        "stream closed before response.completed".into(),
                        None,
                    ));
                }
            };

            // Open processing before closing the wait, for the same reason.
            model_stream_processing_handoff = turn_context
                .turn_timing_state
                .begin_model_stream_processing(&event);
            drop(model_stream_wait_timing_guard);
            sess.services
                .session_telemetry
                .record_responses(&handle_responses, &event);
            record_turn_ttft_metric(&turn_context, &event);

            if !context_baseline_committed && let Some(identity) = attempt_identity.as_ref() {
                let prepared = prepared_attempt.as_ref().unwrap_or(identity);
                let context_baseline_was_bound = bound_context_attempts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .iter()
                    .any(|(sampling_request_id, physical_attempt_id)| {
                        sampling_request_id == &prepared.sampling_request_id
                            && physical_attempt_id == &prepared.physical_attempt_id
                    });
                if !context_baseline_was_bound {
                    // Unchanged world state does not stage a context candidate. Avoid taking the
                    // session-state lock on the first response event when there is nothing to commit.
                    context_baseline_committed = true;
                } else {
                    match sess
                        .commit_context_baseline_candidate(
                            &identity.sampling_request_id,
                            &identity.physical_attempt_id,
                            &prepared.physical_attempt_id,
                        )
                        .await
                    {
                        Ok(true) => context_baseline_committed = true,
                        Ok(false) => {
                            sess.mark_context_baseline_unknown().await;
                            client_session.invalidate_provider_history_inheritance(
                                "prepared context did not match the provider-accepted attempt",
                            );
                            break Err(CodexErr::Fatal(
                                "provider accepted a sampling attempt without a matching prepared context"
                                    .to_string(),
                            ));
                        }
                        Err(err) => {
                            sess.mark_context_baseline_unknown().await;
                            client_session.invalidate_provider_history_inheritance(
                                "authoritative context persistence failed after provider acceptance",
                            );
                            break Err(CodexErr::Fatal(format!(
                                "provider accepted sampling attempt but authoritative context persistence failed: {err}"
                            )));
                        }
                    }
                }
            }

            // A done item need not be preceded by an added item. Neither a
            // local checkpoint nor missing final usage settles a remote effect.
            if let ResponseEvent::OutputItemAdded(item) | ResponseEvent::OutputItemDone(item) = &event
                && !matches!(item, ResponseItem::Reasoning { .. } | ResponseItem::Message { .. }
                    | ResponseItem::AgentMessage { .. } | ResponseItem::FunctionCall { .. }
                    | ResponseItem::CustomToolCall { .. })
                && !matches!(item, ResponseItem::ToolSearchCall { execution, .. } if execution == "client")
            {
                attempt_progress.provider_action_possible = true;
            }
            match event {
                ResponseEvent::Created { response_id } => {
                    attempt_progress.response_id = response_id;
                }
                ResponseEvent::OutputItemDone(mut item) => {
                    attempt_progress.accepted_output = true;
                    // A call ID alone is not replay evidence: a new provider
                    // response can reuse it, and the recorder remaps collisions.
                    let provider_item_id = item.id().filter(|id| !id.is_empty());
                    if let Some(accepted) = provider_item_id.and_then(|id| accepted_tool_items.get(id)) {
                        if accepted == &item {
                            continue;
                        }
                        break Err(CodexErr::Fatal(
                            "provider reused an accepted tool item ID with different content".into(),
                        ));
                    }
                    let accepted_tool_candidate = provider_item_id
                        .filter(|_| match &item {
                            ResponseItem::FunctionCall { .. } | ResponseItem::CustomToolCall { .. } => true,
                            ResponseItem::ToolSearchCall { execution, .. } => execution == "client",
                            _ => false,
                        })
                        .map(|id| (id.clone(), item.clone()));
                    assign_missing_streamed_response_item_id(&mut item, active_item.as_ref());
                    let previously_active_item = active_item.take();
                    let previously_streamed_item = if active_item_is_streaming_to_client {
                        previously_active_item
                    } else {
                        None
                    };
                    active_item_is_streaming_to_client = false;
                    let mut ctx = HandleOutputCtx {
                        sess: sess.clone(),
                        turn_context: turn_context.clone(),
                        turn_store: Arc::clone(&turn_store),
                        tool_runtime: tool_runtime.clone(),
                        cancellation_token: cancellation_token.child_token(),
                        waiting_tool_cancellation_token: waiting_tool_cancellation_token.clone(),
                        response_item_recorder: response_item_recorder.clone(),
                    };

                    let output_result = match Box::pin(handle_output_item_done(
                        &mut ctx,
                        item,
                        previously_streamed_item,
                        &mut earlier_tool_calls_eligible,
                    ))
                    .instrument(handle_responses)
                    .await
                    {
                        Ok(output_result) => output_result,
                        Err(err) => break Err(err),
                    };
                    if let Some(tool_future) = output_result.tool_future {
                        interruption_tool_identities_known &= accepted_tool_candidate.is_some();
                        if let Some((id, item)) = accepted_tool_candidate {
                            accepted_tool_items.insert(id, item);
                        }
                        // Poll every accepted call while the response is streaming. The
                        // runtime still owns repository gates, approvals and cancellation;
                        // FuturesOrdered preserves provider order when relaying results.
                        if output_result.eager_read_eligible {
                            in_flight.push_back(start_eager_tool_future(tool_future));
                        } else {
                            in_flight.push_back(tool_future.into_future().boxed());
                        }
                    }
                    if let Some(agent_message) = output_result.last_agent_message {
                        last_agent_message = Some(agent_message);
                    }
                    if let Some(output) = output_result.assistant_output {
                        if let Some(candidate) = final_message_candidate_from_output(output.clone())
                        {
                            update_final_message_candidate(&mut final_message_candidate, candidate);
                        }
                        assistant_output = Some(output);
                    }
                    needs_follow_up |= output_result.needs_follow_up;
                    tool_result_continuation |= output_result.needs_follow_up;
                }
                ResponseEvent::OutputItemAdded(mut item) => {
                    // A replay still has to finalize and match before it can be ignored.
                    if item.id().is_some_and(|id| accepted_tool_items.contains_key(id)) {
                        continue;
                    }
                    assign_missing_streamed_response_item_id(&mut item, /*active_item*/ None);
                    if let Some(turn_item) = handle_non_tool_response_item(
                        sess.as_ref(),
                        TurnItemContributorPolicy::Skip,
                        &item,
                    )
                    .await
                    {
                        let mut turn_item = turn_item;
                        let stream_item_to_client = !defer_streamed_turn_items_for_contributors
                            && crate::stream_events_utils::deferred_final_output(
                                &turn_context, &turn_item,
                            ).is_none();
                        if stream_item_to_client
                            && let TurnItem::AgentMessage(agent_message) = &mut turn_item
                            && let Some(text) = raw_assistant_output_text_from_item(&item)
                        {
                            agent_message.content =
                                vec![codex_protocol::items::AgentMessageContent::Text { text }];
                        }
                        if stream_item_to_client {
                            sess.emit_turn_item_started(&turn_context, &turn_item).await;
                        }
                        active_item = Some(turn_item);
                        active_item_is_streaming_to_client = stream_item_to_client;
                    }
                }
                ResponseEvent::ServerModel(server_model) => {
                    if !turn_context
                        .server_model_warning_emitted
                        .load(Ordering::Relaxed)
                        && sess
                            .maybe_warn_on_server_model_mismatch(
                                &turn_context, server_model, attempt_identity.as_ref(),
                            )
                            .await
                    {
                        turn_context
                            .server_model_warning_emitted
                            .store(true, Ordering::Relaxed);
                    }
                }
                ResponseEvent::ModelVerifications(verifications) => {
                    if !turn_context
                        .model_verification_emitted
                        .swap(true, Ordering::Relaxed)
                    {
                        sess.emit_model_verification(&turn_context, verifications, attempt_identity.as_ref())
                            .await;
                    }
                }
                ResponseEvent::TurnModerationMetadata(metadata) => {
                    sess.emit_turn_moderation_metadata(&turn_context, metadata)
                        .await;
                }
                ResponseEvent::SafetyBuffering(buffering) => {
                    let update = SafetyBufferingEvent {
                        model: turn_context.model_info.slug.clone(),
                        use_cases: buffering.use_cases,
                        reasons: buffering.reasons,
                        show_buffering_ui: buffering.show_buffering_ui,
                        faster_model: buffering.faster_model,
                    };
                    // Scope suppression to this response, not across retries or turns.
                    if last_safety_buffering.as_ref() != Some(&update) {
                        last_safety_buffering = Some(update.clone());
                        sess.send_response_diagnostic(
                            &turn_context, EventMsg::SafetyBuffering(update), attempt_identity.as_ref(),
                        )
                            .await;
                    }
                }
                ResponseEvent::ServerReasoningIncluded(_) => {}
                ResponseEvent::RateLimits(snapshot) => {
                    // Publish each keyed family before another update selects a different bucket.
                    sess.update_rate_limits(&turn_context, snapshot).await;
                }
                ResponseEvent::Completed {
                    response_id,
                    token_usage,
                    end_turn,
                    ..
                } => {
                    if let Some(identity) = attempt_identity.as_ref() {
                        turn_context.extension_data.insert(identity.clone());
                        turn_context
                            .turn_timing_state
                            .record_model_response_id(&identity.physical_attempt_id, &response_id);
                    }
                    if let Some(input) = client_session.effective_consumption_input() {
                        let offers = turn_context.extension_data.get::<ProviderReadOffers>();
                        let consumed = offers.as_ref().map_or(std::borrow::Cow::Borrowed(input), |offers| {
                            offers.observe_completion(
                                input,
                                client_session.effective_history().map(Arc::as_ref),
                                &turn_context.turn_timing_state,
                            )
                        });
                        sess.mark_tool_history_consumed(
                            &turn_context,
                            &consumed,
                            client_session.effective_history().map_or(input, Arc::as_ref),
                            generation_id.clone(),
                        )
                        .await;
                    }
                    turn_context
                        .turn_timing_state
                        .record_generation_token_usage(token_usage.as_ref());
                    // Anchor usage only after the response prefix is
                    // published. Tool execution and auxiliary work still overlap.
                    let (acknowledged_history, publication_error) =
                        match response_item_recorder.flush_required().await {
                            Ok(()) => (sent_history, None),
                            Err(error) if token_usage.is_some() => (None, Some(error)),
                            Err(error) => {
                                cancellation_token.cancel();
                                break Err(error);
                            }
                        };
                    if publication_error.is_none() {
                        sess.record_completed_reasoning_generation(generation_id, generation_history_start).await;
                    }
                    // Train using the prepared content recipe; timing diagnostics
                    // continue to reject ambiguous attempts and missing metadata.
                    let effective_history = client_session
                        .effective_history()
                        .unwrap_or(&prompt.input)
                        .clone();
                    turn_context
                        .extension_data
                        .insert(prompt.calibration_basis_for_provider(effective_history, 0));
                    let budget_result = sess
                        .record_token_usage_info(
                            &turn_context,
                            token_usage.as_ref(),
                            attempt_identity.as_ref(),
                            acknowledged_history,
                        )
                        .await;
                    // Consumption is still billable if history publication failed.
                    if let Some(error) = publication_error {
                        cancellation_token.cancel();
                        break Err(error);
                    }
                    should_emit_token_count = true;
                    completed_sampling_usage = token_usage;
                    should_emit_turn_diff = true;
                    if let Err(err) = budget_result {
                        break Err(err);
                    }
                    if let Some(false) = end_turn {
                        needs_follow_up = true;
                        server_end_turn_false = true;
                    }
                    let generation_cache_warm = completed_sampling_usage
                        .as_ref()
                        .and_then(|usage| {
                            Some((usage.known_cached_input()?, usage.known_non_cached_input()?))
                        })
                        .is_some_and(|(cached, uncached)| cached > 0 && cached >= uncached);
                    break Ok(UnsettledSamplingRequestResult {
                        needs_follow_up,
                        generation_cache_warm,
                        last_agent_message,
                        assistant_output,
                        tool_result_continuation,
                        server_end_turn_false,
                    });
                }
                ResponseEvent::OutputTextDelta(delta) => {
                    // In review child threads, suppress assistant text deltas; the
                    // UI will show a selection popup from the final ReviewOutput.
                    if let Some(active) = active_item.as_mut() {
                        if !active_item_is_streaming_to_client {
                            continue;
                        }
                        if let TurnItem::AgentMessage(message) = active {
                            let item_id = message.id.as_str();
                            if let Some(event) =
                                emit_streamed_assistant_text_delta(&sess, &turn_context, item_id, delta)
                            .await
                            {
                                apply_partial_agent_message_delta(active, &event);
                            }
                        } else {
                            let event = AgentMessageContentDeltaEvent {
                                thread_id: sess.thread_id.to_string(),
                                turn_id: turn_context.sub_id.clone(),
                                item_id: active.id(),
                                delta,
                            };
                            sess.send_event(
                                &turn_context,
                                EventMsg::AgentMessageContentDelta(event),
                            )
                            .await;
                        }
                    } else {
                        error_or_panic("OutputTextDelta without active item".to_string());
                    }
                }
                ResponseEvent::ToolCallInputDelta { .. } => {}
                ResponseEvent::ReasoningSummaryDelta {
                    delta,
                    summary_index,
                } => {
                    if let Some(active) = active_item.as_mut() {
                        if !active_item_is_streaming_to_client {
                            continue;
                        }
                        if let TurnItem::Reasoning(reasoning) = active {
                            append_partial_reasoning_text(
                                &mut reasoning.summary_text,
                                summary_index,
                                &delta,
                            );
                        }
                        let event = ReasoningContentDeltaEvent {
                            thread_id: sess.thread_id.to_string(),
                            turn_id: turn_context.sub_id.clone(),
                            item_id: active.id(),
                            delta,
                            summary_index,
                        };
                        sess.send_event(&turn_context, EventMsg::ReasoningContentDelta(event))
                            .await;
                    } else {
                        error_or_panic("ReasoningSummaryDelta without active item".to_string());
                    }
                }
                ResponseEvent::ReasoningSummaryPartAdded { summary_index } => {
                    if let Some(active) = active_item.as_ref() {
                        if !active_item_is_streaming_to_client {
                            continue;
                        }
                        let event =
                            EventMsg::AgentReasoningSectionBreak(AgentReasoningSectionBreakEvent {
                                item_id: active.id(),
                                summary_index,
                            });
                        sess.send_event(&turn_context, event).await;
                    } else {
                        error_or_panic("ReasoningSummaryPartAdded without active item".to_string());
                    }
                }
                ResponseEvent::ReasoningSummaryDone { .. } => {}
                ResponseEvent::ReasoningContentDelta {
                    delta,
                    content_index,
                } => {
                    if let Some(active) = active_item.as_mut() {
                        if !active_item_is_streaming_to_client {
                            continue;
                        }
                        if let TurnItem::Reasoning(reasoning) = active {
                            append_partial_reasoning_text(
                                &mut reasoning.raw_content,
                                content_index,
                                &delta,
                            );
                        }
                        let event = ReasoningRawContentDeltaEvent {
                            thread_id: sess.thread_id.to_string(),
                            turn_id: turn_context.sub_id.clone(),
                            item_id: active.id(),
                            delta,
                            content_index,
                        };
                        sess.send_event(&turn_context, EventMsg::ReasoningRawContentDelta(event))
                            .await;
                    } else {
                        error_or_panic("ReasoningRawContentDelta without active item".to_string());
                    }
                }
            }
        };
        // Dropping the stream cancels its mapper. Retire a socket that may still
        // own that response, but keep completed ancestry on a pre-dispatch steer.
        drop(stream);
        if outcome.is_err() || was_steered {
            waiting_tool_cancellation_token.cancel();
        }
        if was_steered {
            // A staged context baseline stays staged, as after any attempt that
            // ended before its first event: its items are already in history
            // and the replay re-binds it. Clearing it made the replay append
            // the full startup context a second time.
            client_session.interrupt_response_for_steering();
            final_message_candidate = None;
        }
        drop(model_stream_processing_handoff);
        drop(sampling_timing_guard);

        // Close only items that were actually streamed. These partial snapshots close
        // the item stream; the unchanged turn result still reports failure or interruption.
        if active_item_is_streaming_to_client
            && let Some(mut item) = active_item.take()
        {
            if let TurnItem::AgentMessage(message) = &mut item {
                message.phase = None;
                message.interruption = Some(if was_steered {
                    "Stream interrupted by new user input before provider item finalization".to_string()
                } else {
                    format!("Provider did not finalize this streamed prefix: {}",
                        outcome.as_ref().err().map(ToString::to_string)
                            .unwrap_or_else(|| "response ended without output_item.done".to_string()))
                });
            }
            sess.emit_turn_item_completed(&turn_context, item).await;
        }
        // Join ordered response recording before publishing tool outputs. Execution
        // already overlaps the stream and does not wait for this response-wide flush.
        if let Err(error) = response_item_recorder.flush().await {
            // Execution may already have started, but outputs must not be relayed
            // without their recorded call prefix. Cancel remaining owned work.
            cancellation_token.cancel();
            return Err(error);
        }

        let tool_blocking_timing_guard = if in_flight.is_empty() && completed_in_flight.is_empty() {
            None
        } else {
            Some(turn_context.turn_timing_state.begin_tool_blocking())
        };
        let required_tool_terminal = drain_in_flight_with_buffer(
            &mut completed_in_flight,
            &mut in_flight,
            sess.clone(),
            turn_context.clone(),
            reconcile_interruption,
        )
        .await;
        drop(tool_blocking_timing_guard);
        let (required_tool_terminal, background_completions, settled_interruption_checkpoint) =
            required_tool_terminal?;

        let terminal = {
            let active_turn = sess.active_turn.lock().await;
            active_turn
                .as_ref()
                .and_then(|active| active.terminal.clone())
                .filter(|terminal| terminal.turn_id() == turn_context.sub_id)
        };
        if let Some(terminal) = terminal
            && terminal.interrupt_pending()
        {
            let generation = terminal.wake_generation_id();
            if let Err(err) = sess.flush_rollout().await {
                let _ = terminal.mark_interrupt_persistence_failed(&generation);
                return Err(CodexErr::Fatal(format!(
                    "failed to durably flush interrupted request_user_input output: {err}"
                )));
            }
            if terminal.mark_interrupt_output_durable(&generation) == TerminalWakeResult::Stale {
                return Err(CodexErr::TurnAborted);
            }
            return Err(CodexErr::TurnAborted);
        }

        // A tool result guarantees another request in this turn. A later assistant
        // item in the same response must not defer already queued mailbox input.
        if tool_result_continuation && required_tool_terminal.is_none() {
            sess.input_queue
                .accept_mailbox_delivery_for_current_turn(&sess.active_turn, &turn_context.sub_id)
                .await;
        }

        if should_emit_token_count {
            // A tool call such as request_user_input can intentionally pause the turn. Emit token
            // counts only after pending tools resolve so clients do not see progress events while the
            // turn is waiting on the user. This also needs to happen before returning cancellation so
            // token usage already recorded from the completed response is still persisted.
            sess.send_token_count_with_attempt(
                &turn_context,
                attempt_identity.as_ref().zip(completed_sampling_usage.as_ref()),
            )
            .await;
        }

        if cancellation_token.is_cancelled() {
            return Err(CodexErr::TurnAborted);
        }

        if reconcile_interruption
            && tool_result_continuation
            && settled_interruption_checkpoint
            && required_tool_terminal.is_none()
            && turn_context.post_tool_stop_reason.get().is_none()
        {
            // The old consumer is gone; no more calls from that response can
            // be admitted. Only continue after its complete tool prefix is saved.
            let checkpoint = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                sess.flush_rollout_after_ordered_commits(turn_context.as_ref()),
            )
            .or_cancel(&cancellation_token)
            .await
            .map_err(|_| CodexErr::TurnAborted)?;
            match checkpoint {
                Ok(Ok(())) => {
                    client_session.replace_websocket_for_recovery();
                    tracing::info!(target: "codex_core::session::turn", {
                        event.name = "codex.responses_interruption_continuation",
                        turn_id = %turn_context.sub_id,
                    }, "continuing from settled tool results without replaying the interrupted request"
                    );
                    attempt_progress.continued_after_interruption = true;
                    // The provider did not complete this response. Don't treat its
                    // streamed draft as a turn result or acknowledge consumption.
                    final_message_candidate = None;
                    should_emit_turn_diff = true;
                    outcome = Ok(UnsettledSamplingRequestResult::continuation(true));
                }
                Ok(Err(error)) => tracing::warn!(target: "codex_core::session::turn",
                    turn_id = %turn_context.sub_id, %error,
                    "interruption recovery could not persist the tool checkpoint"
                ),
                Err(_) => tracing::warn!(target: "codex_core::session::turn",
                    turn_id = %turn_context.sub_id,
                    "interruption recovery timed out persisting the tool checkpoint"
                ),
            }
        }

        let settled_state = {
            let tracker = turn_diff_tracker.lock().await;
            SamplingRequestSettledState {
                mutation_revision: tracker.current_mutation_revision(),
                attributed_mutation_revision: tracker.attributed_mutation_revision(),
                command_mutation_intent_revision: tracker.command_mutation_intent_revision(),
                tool_exposure_revision: turn_context.deferred_tool_activation_revision(),
            }
        };
        let outcome = outcome.map(|result| SamplingRequestResult {
            needs_follow_up: result.needs_follow_up,
            generation_cache_warm: result.generation_cache_warm,
            last_agent_message: result.last_agent_message,
            assistant_output: result.assistant_output,
            final_message_candidate: final_message_candidate.map(|mut candidate| {
                candidate.completion_attempt_id =
                    format!("{}:{}", generation_id.turn_id, generation_id.ordinal);
                turn_context.turn_timing_state.record_final_candidate(
                    &candidate.completion_attempt_id, &candidate.item_id);
                candidate
            }),
            settled_state,
            tool_result_continuation: result.tool_result_continuation,
            server_end_turn_false: result.server_end_turn_false,
            required_tool_terminal,
            background_completions,
        });

        if should_emit_turn_diff {
            let (unified_diff, invalidation_warning) = {
                let mut tracker = turn_diff_tracker.lock().await;
                (
                    tracker.take_unified_diff_if_changed(),
                    tracker.take_invalidation_warning(),
                )
            };
            if let Some(message) = invalidation_warning {
                sess.send_event(
                    &turn_context,
                    EventMsg::Warning(codex_protocol::protocol::WarningEvent {
                        message: message.to_string(),
                    }),
                )
                .await;
                sess.note_steering(&turn_context, "warning", "turn_diff_notice").await;
            }
            if let Some(unified_diff) = unified_diff {
                let msg = EventMsg::TurnDiff(TurnDiffEvent { unified_diff });
                sess.clone().send_event(&turn_context, msg).await;
            }
        }

        // A later local failure returned above must not inherit this stream's source.
        attempt_progress.retry_source = stream_failure_source;
        outcome
    })
}
