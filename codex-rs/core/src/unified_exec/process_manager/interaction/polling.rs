use crate::tools::context::ExecCommandToolOutput;
use crate::unified_exec::generate_chunk_id;
use crate::unified_exec::MIN_YIELD_TIME_MS;
use crate::unified_exec::process::OutputHandles;
use crate::unified_exec::process::UnifiedExecProcess;
use crate::unified_exec::ProcessEntry;
use crate::unified_exec::ProcessStore;
use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::WriteStdinObservation;
use crate::unified_exec::WriteStdinRequest;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use super::PreparedProcessHandles;
use tokio_util::sync::CancellationToken;
use tokio::time::Duration;
use tokio::time::Instant;

use codex_verification::background::Priority as BackgroundPriority;

fn priority(entry: &ProcessEntry) -> BackgroundPriority {
    let state = entry.process.observed_state();
    BackgroundPriority::classify(
        entry.validation_launch,
        state.failure_message.is_some() || state.shutdown.is_some(),
        state.exit_code,
        entry.search_exit_one_is_no_match || entry.search_scope.is_some(),
    )
}

impl UnifiedExecProcessManager {
    pub(super) fn finished_stdin_response(
        store: &ProcessStore,
        request: &WriteStdinRequest<'_>,
    ) -> Option<Result<ExecCommandToolOutput, UnifiedExecError>> {
        let mut response = store.finished_response(request)?;
        if request.close_stdin && let Ok(output) = &mut response {
            output.error = Some("EOF was not sent because the process already exited.".into());
        }
        Some(response)
    }

    /// Recovery-only receipt: the backend was not invoked and no output was
    /// consumed. Passive polls may yield successfully; mutations did not run.
    pub(super) fn unadmitted_interaction_result(
        handles: &PreparedProcessHandles,
        request: &WriteStdinRequest<'_>,
        wait_time: Duration,
    ) -> ExecCommandToolOutput {
        let process_exited = handles.process.has_exited();
        let exit_code = handles.process.exit_code();
        let state = if process_exited {
            "Process exited; output or completion may remain pending."
        } else {
            "Process was still running at observation."
        };
        let error = if request.close_stdin {
            Some("EOF was not sent; the close was not dispatched.".to_string())
        } else if !request.input.is_empty() {
            Some("Input was not delivered; the interaction was not dispatched.".to_string())
        } else {
            None
        };
        const RECOVERY: &str = "Poll the retained session; do not restart the command.";
        let notice = if error.is_some() {
            format!(
                "Interaction admission ended after {:.3}s (deadline or cancellation). {state} {RECOVERY}",
                wait_time.as_secs_f64()
            )
        } else if request.turn_handoff.is_some_and(CancellationToken::is_cancelled) {
            format!(
                "Turn ended while queued. {state} No output was collected. {RECOVERY}"
            )
        } else {
            format!(
                "Interaction deadline expired after {:.3}s queued. {state} No input was requested. {RECOVERY}",
                wait_time.as_secs_f64()
            )
        };
        ExecCommandToolOutput {
            stream_chunks: None,
            stream_ranges: None,
            output_ranges: None,
            collector_complete: None,
            process_output: None,
            environment_receipt: handles.process.environment_receipt(),
            error,
            sandbox_denied: false,
            validation: handles.process.validation(),
            event_call_id: handles.call_id.clone(),
            chunk_id: generate_chunk_id(),
            wall_time: wait_time,
            raw_output: Vec::new(),
            truncation_policy: request.truncation_policy,
            max_output_tokens: request.max_output_tokens,
            quiet_on_success: false,
            process_id: Some(handles.process_id),
            session_capabilities: Some(handles.process.session_capabilities(handles.tty)),
            exit_code,
            process_exited,
            search_no_match: handles.search_exit_one_is_no_match && exit_code == Some(1),
            original_token_count: Some(0),
            search_scope: None,
            hook_command: Some(handles.hook_command.clone()),
            tool_cwd: handles.hook_cwd.clone(),
            raw_output_artifact: handles.process.try_raw_output_artifact(),
            repair_notice: Some(notice),
            validation_receipt_id: None,
            criterion_evidence: None,
            pending_deferred_completions: Vec::new(),
        }
    }

    pub(super) async fn prepare_process_handles(
        &self,
        process_id: u32,
        expected_process: &Arc<UnifiedExecProcess>,
    ) -> Result<PreparedProcessHandles, UnifiedExecError> {
        let mut store = self.process_store.lock().await;
        let entry = store
            .processes
            .get_mut(&process_id)
            .ok_or(UnifiedExecError::UnknownProcessId { process_id })?;
        if !Arc::ptr_eq(&entry.process, expected_process) {
            return Err(UnifiedExecError::UnknownProcessId { process_id });
        }
        entry.last_used = Instant::now();
        let OutputHandles {
            output_buffer,
            output_notify,
            output_closed,
            output_closed_notify,
            cancellation_token,
            ..
        } = entry.process.output_handles();
        let session = entry.session.upgrade();
        let pause_state = session.as_ref().map(|session| session.subscribe_elicitation_pause_state());
        let terminal_tasks = session.as_ref().map(|session| session.terminal_tasks.clone());

        Ok(PreparedProcessHandles {
            process: Arc::clone(&entry.process),
            output_buffer,
            output_notify,
            output_closed,
            output_closed_notify,
            cancellation_token,
            pause_state,
            call_id: entry.call_id.clone(),
            search_scope: entry.search_scope.clone(),
            hook_command: entry.hook_command.clone(),
            hook_cwd: entry.hook_cwd.clone(),
            process_id: entry.process_id,
            search_exit_one_is_no_match: entry.search_exit_one_is_no_match,
            tty: entry.tty,
            validation_launch: entry.validation_launch,
            terminal_tasks,
        })
    }

    pub(super) fn background_completion_ready(entry: &ProcessEntry) -> bool {
        !entry.tty
            && !entry.initial_exec_command_active.load(Ordering::Acquire)
            && entry.process.terminal_output_is_ready()
            && entry.session.upgrade().is_some_and(|session| {
                !session.command_completion_requires_hook()
                    && entry.parent_call_id.as_deref().is_none_or(|parent| {
                        !session.services.code_mode_service
                            .reserves_command_collection(&entry.launch_turn_id, parent)
                    })
            })
    }

    /// Terminal results of yielded background commands that exited before the
    /// next model-visible boundary (event-driven completion delivery).
    ///
    /// Only noninteractive processes whose launching call already returned a
    /// live handle, whose output is closed and whose terminal completion is
    /// ready qualify. Each result comes from the ordinary empty-input poll, so
    /// the process retires exactly as if the model had polled it and a later
    /// poll receives the same retained finished result. Running, interactive,
    /// mid-launch, shutting-down and currently interacting processes are left
    /// untouched for the model's own poll. The ordered commit owner supplies
    /// the batch so cancelling this future saves the already collected prefix.
    pub(crate) async fn collect_exited_background_results(
        &self,
        truncation_policy: codex_utils_output_truncation::TruncationPolicy,
        max_output_tokens: usize,
        limit: usize,
        process_ids: Option<&[u32]>,
        results: &mut Vec<(u32, ExecCommandToolOutput)>,
    ) {
        let mut candidates = {
            let store = self.process_store.lock().await;
            // A live drain can evict a settled receipt from the bounded
            // replay cache. Secure already tracked results before that write.
            if let Some(ids) = process_ids {
                Self::recover_finished_background(&store, ids, limit, results);
                if results.len() >= limit {
                    return;
                }
            }
            store
                .processes
                .values()
                .filter(|entry| {
                    process_ids.is_none_or(|ids| ids.contains(&entry.process_id))
                        && Self::background_completion_ready(entry)
                        && entry.process.interaction_lock().try_lock().is_ok()
                })
                .map(|entry| (priority(entry), entry.last_used, entry.process_id))
                .collect::<Vec<_>>()
        };
        candidates.sort_unstable();
        // A continuous stream of newer failures must not starve the oldest
        // ready owner. A busy candidate that loses the race uses no slot.
        let slots = limit.saturating_sub(results.len());
        if slots > 1 && candidates.len() > slots
            && let Some((oldest, _)) = candidates.iter().enumerate()
                .min_by_key(|(_, (_, time, id))| (*time, *id))
            && oldest >= slots
        {
            candidates[slots - 1..=oldest].rotate_right(1);
        }
        for (_, _, process_id) in candidates {
            if results.len() >= limit {
                break;
            }
            let request = WriteStdinRequest {
                process_id,
                input: "",
                close_stdin: false,
                acknowledge_only: false,
                yield_time_ms: MIN_YIELD_TIME_MS,
                max_output_tokens: Some(max_output_tokens),
                truncation_policy,
                nested_deadline: None,
                turn_handoff: None,
            };
            // Any chunk this poll consumed must reach the model, including a
            // partial drain that still names its session for the remainder.
            match self
                .write_stdin_with_observation_mode(
                    request,
                    WriteStdinObservation::BackgroundCompletion,
                    None,
                )
                .await
            {
                // A contended, unadmitted observation owns no delta or
                // verdict. Keep the handle for a later ready-only sweep.
                Ok(output) if output.process_id.is_some()
                    && output.raw_output.is_empty()
                    && output.output_ranges.is_none()
                    && output.stream_ranges.is_none()
                    && output.error.is_none() => continue,
                Ok(output) => results.push((process_id, output)),
                Err(UnifiedExecError::ProcessFailedWithOutput { output, .. }) => {
                    results.push((process_id, *output));
                }
                Err(UnifiedExecError::ToolHistoryPersistence { output: Some(output), .. }) => {
                    results.push((process_id, *output));
                }
                Err(error) => {
                    tracing::debug!(target: "codex_core::unified_exec::process_manager", process_id, %error, "background completion receipt unavailable");
                }
            }
        }

        // A competing poll may have retired a candidate since the scan.
        if let Some(ids) = process_ids.filter(|_| results.len() < limit) {
            let store = self.process_store.lock().await;
            Self::recover_finished_background(&store, ids, limit, results);
        }
    }

    // Only the targeted pre-capture sweep may recover a poll that settled
    // after its request's signals. IDs are never reissued and the finished
    // cache retains terminal facts, not consumed output.
    fn recover_finished_background(
        store: &ProcessStore,
        ids: &[u32],
        limit: usize,
        results: &mut Vec<(u32, ExecCommandToolOutput)>,
    ) {
        for (id, output, _) in &store.finished {
            if results.len() >= limit {
                break;
            }
            if ids.contains(id)
                && !results.iter().any(|(collected, _)| collected == id)
                && store.issued_process_incarnation(*id).is_some()
                && output.process_output.as_ref().is_some_and(|snapshot| snapshot.output_closed)
                && output.collected_command_passed().is_some()
            {
                results.push((*id, output.clone()));
            }
        }
    }
}
