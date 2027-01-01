//! Owns the output returned when a process fails.

use std::sync::Arc;

use codex_utils_path_uri::PathUri;
use tokio::time::Instant;

use crate::unified_exec::ExecCommandRequest;
use crate::unified_exec::UnifiedExecContext;
use crate::tools::context::ExecCommandToolOutput;
use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::process::UnifiedExecProcess;
use crate::unified_exec::process_manager::OUTPUT_FINALIZATION_RESERVE;
use crate::unified_exec::process_manager::completion::process_response;
use crate::unified_exec::process_manager::cleanup::settle_termination;
use crate::unified_exec::process_manager::interaction::PreparedProcessHandles;
use crate::unified_exec::process_manager::interaction::WriteStdinRequest;

pub(super) struct FailureOutputContext {
    pub(super) call_id: String,
    pub(super) hook_command: String,
    pub(super) hook_cwd: Option<PathUri>,
    pub(super) tty: bool,
    pub(super) truncation_policy: codex_utils_output_truncation::TruncationPolicy,
    pub(super) max_output_tokens: Option<usize>,
}

impl FailureOutputContext {
    pub(super) fn for_exec(context: &UnifiedExecContext, request: &ExecCommandRequest) -> Self {
        Self {
            call_id: context.call_id.clone(),
            hook_command: request.hook_command.clone(),
            hook_cwd: Some(request.cwd.clone()),
            tty: request.tty,
            truncation_policy: context.turn.model_info.truncation_policy.into(),
            max_output_tokens: request.max_output_tokens,
        }
    }
}

impl UnifiedExecProcessManager {
    pub(in crate::unified_exec::process_manager) async fn fail_process_with_message(
        &self,
        process_id: u32,
        process: &Arc<UnifiedExecProcess>,
        message: String,
        metadata: FailureOutputContext,
        terminal_tasks: Option<&tokio_util::task::TaskTracker>,
        bound: Instant,
    ) -> UnifiedExecError {
        let started = Instant::now();
        if let Some(tasks) = terminal_tasks {
            let cleanup = {
                // Serialize only the transfer to a tracked owner, never the
                // termination operation. Ordinary output polls do not retry it.
                let _owner_gate = self
                    .pending_cleanup_owners
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if process.termination_was_requested() {
                    None
                } else {
                    process.request_cancellation();
                    let process = Arc::clone(process);
                    let owners = Arc::clone(&self.pending_cleanup_owners);
                    Some(tasks.spawn(async move {
                        // Cancellation was requested above, so a passive
                        // retirement must not count as confirmation here.
                        settle_termination(
                            &owners, process_id, &process, process.terminate_confirmed(),
                        )
                        .await
                    }))
                }
            };
            // A concurrent termination owns cleanup, not this failure.
            // Publishing a late correction takes the owner gate again.
            process.record_failure(message.clone());
            if let Some(cleanup) = cleanup {
                let _ = tokio::time::timeout_at(bound - OUTPUT_FINALIZATION_RESERVE, cleanup).await;
            }
        }
        self.process_failure_output(process_id, process, message, metadata, started, bound)
            .await
    }

    async fn process_failure_output(
        &self,
        process_id: u32,
        process: &Arc<UnifiedExecProcess>,
        mut message: String,
        metadata: FailureOutputContext,
        started: Instant,
        bound: Instant,
    ) -> UnifiedExecError {
        // Observe terminal publication before taking the final snapshot, not
        // after consuming any bytes. A pending publisher retains its own work.
        let snapshot_bound = bound - OUTPUT_FINALIZATION_RESERVE / 2;
        // A deadline can already own termination when this observer sees
        // root exit. Give its confirmation the same bounded handback budget.
        if process.has_exited() && process.shutdown_is_pending() {
            let _ = tokio::time::timeout_at(snapshot_bound, process.settle_shutdown()).await;
        }
        let terminal_completion = if process.has_exited() && !process.shutdown_is_pending() {
            tokio::time::timeout_at(snapshot_bound, process.wait_for_terminal_completion())
                .await
                .ok()
        } else {
            None
        };
        let process_output =
            tokio::time::timeout_at(snapshot_bound, process.snapshot_tool_output(metadata.tty))
                .await
                .ok();
        let raw_output_artifact = tokio::time::timeout_at(snapshot_bound, process.raw_output_artifact())
            .await
            .ok()
            .flatten()
            .or_else(|| process.try_raw_output_artifact());
        let process_exited = process.has_exited();
        let mut output = ExecCommandToolOutput {
            process_output,
            process_id: Some(process_id),
            hook_command: Some(metadata.hook_command),
            tool_cwd: metadata.hook_cwd,
            raw_output_artifact,
            ..process_response(
                process,
                metadata.call_id,
                started.elapsed(),
                metadata.truncation_policy,
                metadata.max_output_tokens,
                process_exited.then(|| process.exit_code()).flatten(),
                process_exited,
                // A failed command never reports a mere search miss.
                /*classified_search*/ false,
            )
        };
        let handles = process.output_handles();
        // If either lock contends until the handback bound, report no newly
        // consumed bytes. Neither the worker nor a timed-out poll acknowledges
        // bytes. No suspension follows a successful commit.
        let commit = async {
            let (mut buffer, store) = loop {
                {
                    let buffer = handles.output_buffer.lock().await;
                    if let Ok(store) = self.process_store.try_lock() {
                        break (buffer, store);
                    }
                }
                // Wait for contention to clear without pinning output delivery.
                drop(self.process_store.lock().await);
            };
            let matches = store.processes.get(&process_id)
                .is_some_and(|entry| Arc::ptr_eq(&entry.process, process));
            if !matches {
                output.process_id = None;
                return None;
            }
            buffer.collect_pending_output();
            (output.raw_output, output.output_ranges) =
                buffer.projected_pending_output(process.output_is_closed());
            output.collector_complete = buffer.pending_output().map(crate::unified_exec::head_tail_buffer::HeadTailBuffer::output_is_exact);
            output.stream_ranges = buffer.pending_stream_ranges();
            buffer.acknowledge_pending_output();
            if terminal_completion.is_some()
                && output.process_exited
                && output.process_output.as_ref().is_some_and(|snapshot| snapshot.output_closed)
                && Self::process_can_retire(process, &buffer)
            {
                output.process_id = None;
                return Some(store);
            }
            None
        };
        // Confirmation may arrive while we wait for the commit locks. Take
        // the disposition after deciding custody and keep the retirement
        // gate until the caller and the replay have the same terminal facts.
        let retired = tokio::time::timeout_at(bound, commit).await.ok().flatten();
        let state = process.observed_state();
        let capabilities = process.capabilities_for_state(metadata.tty, &state);
        output.session_capabilities = Some(capabilities);
        output.process_exited = state.has_exited;
        output.exit_code = state.exit_code.filter(|_| state.has_exited);
        output.environment_receipt = process.environment_receipt();
        match capabilities.shutdown {
            Some(crate::tools::context::ExecShutdownStatus::ShutdownUncertain) => {
                let cause = state.shutdown_error.unwrap_or_else(|| "outcome is uncertain".into());
                message.push_str(&format!("; process termination was not confirmed: {cause}"));
            }
            Some(crate::tools::context::ExecShutdownStatus::CancellationRequested) => {
                message.push_str("; process termination has not been confirmed");
                if output.process_id.is_some() {
                    message.push_str("; poll the retained session");
                }
            }
            _ => {}
        }
        output.raw_output.push(b'\n');
        output.raw_output.extend_from_slice(message.as_bytes());
        output.error = Some(match &terminal_completion {
            Some(Err(error)) => format!("{message}; tool-history persistence failed: {error}"),
            _ => message.clone(),
        });
        if let Some(mut store) = retired {
            store.retire(process_id, &output);
        }
        if let Some(Err(error)) = terminal_completion {
            return UnifiedExecError::ToolHistoryPersistence {
                message: error,
                exit_code: output.exit_code,
                duration: output.wall_time,
                event_call_id: Some(output.event_call_id.clone()),
                output: Some(Box::new(output)),
            };
        }
        UnifiedExecError::ProcessFailedWithOutput {
            message,
            output: Box::new(output),
        }
    }
}

impl FailureOutputContext {
    pub(super) fn for_stdin(handles: &PreparedProcessHandles, request: &WriteStdinRequest<'_>) -> Self {
        Self {
            call_id: handles.call_id.clone(),
            hook_command: handles.hook_command.clone(),
            hook_cwd: handles.hook_cwd.clone(),
            tty: handles.tty,
            truncation_policy: request.truncation_policy,
            max_output_tokens: request.max_output_tokens,
        }
    }
}
