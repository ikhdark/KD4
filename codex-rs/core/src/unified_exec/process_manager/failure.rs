//! Owns the output returned when a process fails.

use std::sync::Arc;

use codex_utils_path_uri::PathUri;
use tokio::time::Instant;

use crate::unified_exec::ExecCommandRequest;
use crate::unified_exec::UnifiedExecContext;
use crate::tools::context::ExecCommandToolOutput;
use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::generate_chunk_id;
use crate::unified_exec::process::UnifiedExecProcess;
use crate::unified_exec::process_manager::OUTPUT_FINALIZATION_RESERVE;
use crate::unified_exec::process_manager::terminal_append::note_background_termination;
use crate::unified_exec::process_manager::interaction::PreparedProcessHandles;
use crate::unified_exec::process_manager::interaction::WriteStdinRequest;

pub(super) struct FailureOutputContext {
    pub(super) call_id: String,
    pub(super) hook_command: String,
    pub(super) hook_cwd: Option<PathUri>,
    pub(super) tty: bool,
    pub(super) truncation_policy: codex_utils_output_truncation::TruncationPolicy,
    pub(super) max_output_tokens: Option<usize>,
    pub(super) executor_cancelled: bool,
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
            executor_cancelled: false,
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
                    if metadata.executor_cancelled {
                        process.request_executor_cancellation();
                    } else {
                        process.request_cancellation();
                    }
                    let process = Arc::clone(process);
                    let owners = Arc::clone(&self.pending_cleanup_owners);
                    Some(tasks.spawn(async move {
                        let result = process.terminate_confirmed().await;
                        if result.is_ok() {
                            note_background_termination(&owners, process_id, &process);
                        }
                        result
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
        let terminal_error = if process.has_exited() && !process.shutdown_is_pending() {
            tokio::time::timeout_at(snapshot_bound, process.wait_for_terminal_completion())
                .await
                .ok()
                .and_then(Result::err)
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
            stream_chunks: None,
            stream_ranges: None,
            environment_receipt: process.environment_receipt(),
            output_ranges: None,
            collector_complete: None,
            process_output,
            error: None,
            sandbox_denied: false,
            validation: process.validation(),
            event_call_id: metadata.call_id,
            chunk_id: generate_chunk_id(),
            wall_time: started.elapsed(),
            raw_output: Vec::new(),
            truncation_policy: metadata.truncation_policy,
            max_output_tokens: metadata.max_output_tokens,
            quiet_on_success: false,
            process_id: Some(process_id),
            session_capabilities: None,
            exit_code: process_exited.then(|| process.exit_code()).flatten(),
            process_exited,
            search_no_match: false,
            original_token_count: None,
            search_scope: None,
            hook_command: Some(metadata.hook_command),
            tool_cwd: metadata.hook_cwd,
            raw_output_artifact,
            repair_notice: None,
            validation_receipt_id: None,
            criterion_evidence: None,
            pending_deferred_completions: Vec::new(),
        };
        let handles = process.output_handles();
        // If either lock contends until the handback bound, report no newly
        // consumed bytes. Neither the worker nor a timed-out poll acknowledges
        // bytes. No suspension follows a successful commit.
        let commit = async {
            let (mut buffer, mut store) = loop {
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
            output.collector_complete = buffer.pending_output().map(|report| report.output_is_exact());
            output.stream_ranges = buffer.pending_stream_ranges();
            buffer.acknowledge_pending_output();
            if output.process_exited
                && output.process_output.as_ref().is_some_and(|snapshot| snapshot.output_closed)
                && Self::process_can_retire(process, &buffer)
            {
                store.remove(process_id);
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
        output.error = Some(message.clone());
        if let Some(mut store) = retired {
            store.remember_finished(process_id, &output);
        }
        if let Some(error) = terminal_error {
            return UnifiedExecError::ToolHistoryPersistence {
                message: error,
                exit_code: output.exit_code.unwrap_or(-1),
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
            executor_cancelled: false,
        }
    }
}
