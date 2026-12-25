//! An early terminal check avoids wasted preparation. Only the callback holds
//! the sampling gate through persistence and hands its permit to transport.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::NextSampleBlockReason;
use codex_protocol::protocol::SamplingBoundaryItem;
use codex_protocol::protocol::SamplingGenerationId;
use codex_protocol::protocol::ToolLifecycleTimerWait;
use codex_protocol::protocol::ToolLifecycleWakeReason;
use codex_protocol::protocol::ToolManifestItem;
use tokio_util::sync::CancellationToken;

use crate::client::AttemptPreparedCallback;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::state::SamplingAdmission;
use crate::state::TerminalWakeResult;
use crate::state::TurnTerminalCoordinator;
use crate::turn_timing::TurnLocalPhase;
use crate::turn_timing::TurnTimingState;

use crate::session::turn::sample_readiness::record_sampling_timer_reconciliation;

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

pub(super) async fn precheck(
    sess: &Session,
    turn_context: &TurnContext,
    active_without_pending_passes: &mut u8,
) -> CodexResult<Arc<TurnTerminalCoordinator>> {
    let terminal = {
        let active_turn = sess.active_turn.lock().await;
        active_turn
            .as_ref()
            .and_then(|active| active.terminal.as_ref())
            .filter(|terminal| terminal.turn_id() == turn_context.sub_id)
            .cloned()
            .ok_or(CodexErr::TurnAborted)?
    };
    let expected_generation = match terminal.sampling_admission() {
        SamplingAdmission::Allowed(()) => return Ok(terminal),
        SamplingAdmission::Closed => return Err(CodexErr::TurnAborted),
        SamplingAdmission::Fenced(generation) => generation,
    };
    let timing = &turn_context.turn_timing_state;
    timing.record_next_sample_block_reason_async(NextSampleBlockReason::WaitingForGate).await;
    let wait_started_at_ms = timing.monotonic_offset_ms();
    let _sampling_waiter = SamplingGateWaiterGuard::new(Arc::clone(timing));
    Err(fenced_sampling_error(
        &terminal,
        &expected_generation,
        timing,
        wait_started_at_ms,
        active_without_pending_passes,
        "sampling_interrupt_resolution",
        "sampling interrupt resolution",
    ).await)
}

// The caller owns the waiter guard and elapsed-time origin; dispatch includes
// gate acquisition while precheck measures interrupt resolution alone.
async fn fenced_sampling_error(
    terminal: &TurnTerminalCoordinator,
    expected_generation: &SamplingGenerationId,
    timing: &TurnTimingState,
    wait_started_at_ms: u64,
    active_without_pending_passes: &mut u8,
    wait_kind: &'static str,
    event: &'static str,
) -> CodexErr {
    let wake = timing.observe_wait(
        "sampling", "sampling:interrupt-resolution",
        codex_protocol::timing::TurnTimingBlockingCategory::DependencyWait,
        terminal.wait_for_interrupt_resolution(expected_generation),
    ).await;
    let elapsed = timing.monotonic_offset_ms().saturating_sub(wait_started_at_ms);
    let (wake_reason, error) = match wake {
        TerminalWakeResult::Stale => (ToolLifecycleWakeReason::Retry, CodexErr::TurnAborted),
        TerminalWakeResult::Applied => (ToolLifecycleWakeReason::Completed, CodexErr::TurnAborted),
        TerminalWakeResult::PersistenceFailed => (
            ToolLifecycleWakeReason::Completed,
            CodexErr::Fatal("interrupted request_user_input output was not durably persisted".to_string()),
        ),
    };
    record_sampling_timer_reconciliation(
        timing,
        ToolLifecycleTimerWait {
            wait_kind: wait_kind.to_string(),
            effective_timeout_ms: Some(elapsed),
            wake_reason,
            ..Default::default()
        },
        active_without_pending_passes,
        event,
    )
    .await;
    error
}

/// The stream commits a staged baseline only for the request and physical
/// attempt that the transport actually prepared.
pub(super) type BoundContextAttempts = Arc<Mutex<HashSet<(String, String)>>>;

pub(super) async fn prepare_callback(
    boundary_session: Arc<Session>,
    boundary_turn_context: Arc<TurnContext>,
    boundary_request_effort: Option<ReasoningEffort>,
    boundary_cancellation_token: CancellationToken,
    terminal: Arc<TurnTerminalCoordinator>,
    pending_tool_manifest: &Arc<Mutex<Option<ToolManifestItem>>>,
) -> (AttemptPreparedCallback, BoundContextAttempts) {
    let boundary_turn_id = boundary_turn_context.sub_id.clone();
    let boundary_turn_timing = Arc::clone(&boundary_turn_context.turn_timing_state);
    let (mut boundary_runtime_identity, boundary_harness_build) =
        boundary_turn_context.runtime_identity().await;
    if let Some(manifest) = pending_tool_manifest
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
    {
        boundary_runtime_identity.insert("tool_manifest_v1".to_string(), manifest.hash.clone());
    }
    let bound_context_attempts = Arc::new(Mutex::new(HashSet::new()));
    let boundary_bound_context_attempts = Arc::clone(&bound_context_attempts);
    let boundary_pending_tool_manifest = Arc::clone(pending_tool_manifest);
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
                    return Err(fenced_sampling_error(
                        &terminal,
                        &expected_generation,
                        &turn_timing_state,
                        wait_started_at_ms,
                        &mut active_without_pending_passes,
                        "sampling_gate_acquisition_and_resolution",
                        "sampling gate fenced",
                    ).await);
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
    (attempt_prepared, bound_context_attempts)
}

pub(in crate::session) async fn persist_sampling_prefix_before_dispatch(
    sess: &Session,
    manifest: Option<codex_protocol::protocol::ToolManifestItem>,
    boundary: codex_protocol::protocol::SamplingBoundaryItem,
) -> CodexResult<()> {
    let manifest_hash = manifest.as_ref().map(|manifest| manifest.hash.clone());
    let has_manifest = manifest.is_some();
    let mut prefix = Vec::with_capacity(if has_manifest { 2 } else { 1 });
    if let Some(manifest) = manifest {
        prefix.push(codex_protocol::protocol::RolloutItem::ToolManifest(
            manifest,
        ));
    }
    prefix.push(codex_protocol::protocol::RolloutItem::SamplingBoundary(
        boundary,
    ));
    sess.persist_rollout_items_ordered(prefix.as_slice())
        .await
        .map_err(|err| {
            CodexErr::Fatal(if has_manifest {
                format!("failed to order tool manifest before provider dispatch: {err}")
            } else {
                format!("failed to order sampling boundary before provider dispatch: {err}")
            })
        })?;
    if let Some(manifest_hash) = manifest_hash {
        *sess
            .queued_tool_manifest_hash
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(manifest_hash);
    }
    Ok(())
}
