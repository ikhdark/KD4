use codex_utils_output_truncation::approx_token_count;
use crate::tools::context::ExecCommandToolOutput;
use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::generate_chunk_id;
use crate::unified_exec::head_tail_buffer::HeadTailBuffer;
use crate::unified_exec::process::OutputBuffer;
use crate::unified_exec::process::UnifiedExecProcess;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use super::FailureOutputContext;
use super::OUTPUT_FINALIZATION_RESERVE;
use super::ProcessStatus;
use super::cleanup::note_background_termination;
use super::failure_handback_bound;
use tokio::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

pub(super) async fn finish_exited_process_result(
    process: Option<&Arc<UnifiedExecProcess>>,
    mut result: Result<ExecCommandToolOutput, UnifiedExecError>,
    duration: Duration,
    hard_deadline: Option<Instant>,
) -> Result<ExecCommandToolOutput, UnifiedExecError> {
    // A failure already carries the owner's bounded observations. In
    // particular do not wait again after its output has been acknowledged.
    if let Some(process) = process
        && match &result {
            Ok(response) => response.process_exited,
            Err(
                UnifiedExecError::ProcessFailedWithOutput { .. }
                | UnifiedExecError::ToolHistoryPersistence { .. },
            ) => false,
            Err(_) => process.has_exited() && !process.shutdown_is_pending(),
        }
    {
        let completion = match hard_deadline {
            Some(bound) => {
                match tokio::time::timeout_at(bound, process.wait_for_terminal_completion()).await {
                    Ok(completion) => completion,
                    Err(_) => {
                        if let Ok(response) = &mut result
                            && response.process_id.is_some()
                        {
                            let notice = "Process exited; completion bookkeeping is pending. Poll the retained session; do not rerun the command.";
                            // The handler and its caller both finish an exited
                            // process; the second bounded wait must not repeat it.
                            if !response
                                .repair_notice
                                .as_deref()
                                .is_some_and(|receipt| receipt.contains(notice))
                            {
                                response.repair_notice =
                                    Some(match response.repair_notice.take() {
                                        Some(receipt) => format!("{receipt}\n{notice}"),
                                        None => notice.to_string(),
                                    });
                            }
                        }
                        return result;
                    }
                }
            }
            None => {
                match tokio::time::timeout_at(
                    failure_handback_bound(None),
                    process.wait_for_terminal_completion(),
                )
                .await
                {
                    Ok(completion) => completion,
                    Err(_) => return result,
                }
            }
        };
        if let Err(message) = completion {
            let observed = result.ok().map(Box::new);
            return Err(UnifiedExecError::ToolHistoryPersistence {
                message,
                exit_code: process.exit_code().unwrap_or(-1),
                duration,
                event_call_id: observed.as_ref().map(|response| response.event_call_id.clone()),
                output: observed,
            });
        }
    }
    result
}

impl UnifiedExecProcessManager {
    pub(super) async fn fail_process_with_message(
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

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn finish_and_acknowledge(
        &self,
        process: &Arc<UnifiedExecProcess>,
        output_buffer: &OutputBuffer,
        tty: bool,
        response: ExecCommandToolOutput,
        observed: bool,
        duration: Duration,
        deadline: Instant,
    ) -> Result<ExecCommandToolOutput, UnifiedExecError> {
        let mut result = finish_exited_process_result(Some(process), Ok(response), duration, Some(deadline)).await;
        let response = match &mut result {
            Ok(response) => response,
            Err(UnifiedExecError::ToolHistoryPersistence { message, output: Some(output), .. }) => {
                output.error = Some(message.clone());
                output.as_mut()
            }
            Err(_) => return result,
        };
        if !observed
            || (response.process_exited && !process.terminal_completion_is_ready())
            || tokio::time::timeout_at(deadline, self.acknowledge_output(process, output_buffer, tty, response))
                .await.is_err()
        {
            response.withhold_unacknowledged_output();
            // Cursor commitment may be skipped or time out. Lifecycle facts
            // still belong to the exact process selected by the poll.
            if response.process_id.is_none() && process.shutdown_status().is_some() {
                response.session_capabilities = Some(process.session_capabilities(tty));
            }
        }
        result
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Acquire both owners before acknowledging so cancellation cannot drop a committed result"
    )]
    async fn acknowledge_output(
        &self,
        process: &Arc<UnifiedExecProcess>,
        output_buffer: &OutputBuffer,
        tty: bool,
        response: &mut ExecCommandToolOutput,
    ) {
        // Capture immutable terminal streams before taking either commit lock.
        // A response prepared while output was pending has no snapshot yet.
        let terminal_output = if response.process_exited && process.output_is_closed() {
            let snapshot = process.snapshot_tool_output(tty).await;
            // EOF and artifact publication can follow the observation cutoff
            // while the exit watcher finishes. Keep its latest recovery handle.
            if let Some(artifact) = process.try_raw_output_artifact() {
                response.raw_output_artifact = Some(artifact);
            }
            // Fold a late, lossless pipe tail into this still-unacknowledged
            // report. Preserve separate polls for gaps, binary streams and
            // display-only notices rather than sacrificing an exact delta.
            if response.process_id.is_some()
                && snapshot.aggregated_output_is_exact
                && snapshot.streams_are_exact
                && let Ok(mut buffer) = output_buffer.try_lock()
                && buffer.has_uncollected_output()
                && buffer.output_ranges().is_some()
                && std::str::from_utf8(&snapshot.stdout).is_ok()
                && std::str::from_utf8(&snapshot.stderr).is_ok()
            {
                buffer.collect_pending_output();
                (response.raw_output, response.output_ranges) = buffer.projected_pending_output(true);
                response.collector_complete = buffer.pending_output().map(|report| report.output_is_exact());
                response.stream_ranges = buffer.pending_stream_ranges();
                response.original_token_count =
                    Some(approx_token_count(&String::from_utf8_lossy(&response.raw_output)));
            }
            Some(snapshot)
        } else {
            None
        };
        let stream_chunks = process.stream_chunks(response.stream_ranges.as_ref(), tty).await;
        // Acquire both owners before acknowledging. No await follows the commit,
        // so cancellation cannot consume evidence and then lose the result.
        let mut buffer = output_buffer.lock().await;
        let mut store = self.process_store.lock().await;
        response.stream_chunks = stream_chunks;
        let Some(id) = response.process_id.filter(|id| {
            store.processes.get(id).is_some_and(|entry| Arc::ptr_eq(&entry.process, process))
        }) else {
            // An explicit retirement can race with a poll that already owns
            // this incarnation. Return its snapshot without committing a
            // cursor or returning a handle for an entry that no longer exists.
            response.process_id = None;
            response.session_capabilities =
                process.shutdown_status().map(|_| process.session_capabilities(tty));
            response.process_output = terminal_output;
            return;
        };
        buffer.acknowledge_pending_output();
        if response.process_exited
            && terminal_output.is_some()
            && Self::process_can_retire(process, &buffer)
        {
            store.remove(id);
            response.process_id = None;
            response.session_capabilities = process.shutdown_status().map(|_| process.session_capabilities(tty));
            response.process_output = terminal_output;
            process.attach_native_validation_proof(response);
            store.remember_finished(id, response);
        }
    }

    /// Consume only an already-complete exact incarnation. Every fallible
    /// readiness check precedes the output acknowledgement/finished-result commit.
    pub(crate) fn try_finish_for_packet(
        &self,
        process_id: u32,
        incarnation: Uuid,
        truncation_policy: codex_utils_output_truncation::TruncationPolicy,
        max_output_tokens: Option<usize>,
    ) -> Option<ExecCommandToolOutput> {
        let entry = {
            let store = self.process_store.try_lock().ok()?;
            if let Some(entry) = store.processes.get(&process_id) {
                if entry.process.incarnation() != incarnation
                    || entry.initial_exec_command_active.load(Ordering::Acquire)
                {
                    return None;
                }
                entry.clone()
            } else {
                if store.issued_process_incarnation(process_id) != Some(incarnation) {
                    return None;
                }
                let (_, response, _) = store.finished.iter().find(|(id, _, _)| *id == process_id)?;
                // Replay the lifecycle facts without re-delivering consumed
                // output; the finished cache already cleared those ranges.
                let mut response = response.clone();
                response.truncation_policy = truncation_policy;
                response.max_output_tokens = max_output_tokens;
                return Some(response);
            }
        };
        let process = &entry.process;
        let _interaction = process.interaction_lock().try_lock_owned().ok()?;
        let (snapshot, artifact) = process.try_terminal_output(entry.tty)?;
        let handles = process.output_handles();
        let mut buffer = handles.output_buffer.try_lock().ok()?;
        let mut store = self.process_store.try_lock().ok()?;
        // Cancellation may have been requested since the ready-only snapshot.
        // Recheck under the same store gate that admits shutdown before
        // consuming bytes or retiring this incarnation.
        if !store.processes.get(&process_id).is_some_and(|current| Arc::ptr_eq(&current.process, process))
            || process.shutdown_is_pending()
        {
            return None;
        }
        buffer.collect_pending_output();
        let (raw_output, output_ranges) = buffer.projected_pending_output(true);
        let stream_ranges = buffer.pending_stream_ranges();
        let exit_code = process.exit_code();
        // This recovery response carries process lifetime, not handler
        // elapsed. End-to-end comparisons use codex.exec.handler_completed.
        let wall_time = snapshot.process_duration.unwrap_or_default();
        let mut response = ExecCommandToolOutput {
            stream_chunks: snapshot.stream_chunks(stream_ranges.as_ref()),
            process_output: Some(snapshot), error: process.failure_message(),
            sandbox_denied: false,
            environment_receipt: process.environment_receipt(),
            validation: process.validation(), event_call_id: entry.call_id,
            chunk_id: generate_chunk_id(), wall_time,
            original_token_count: Some(approx_token_count(&String::from_utf8_lossy(&raw_output))),
            raw_output, output_ranges, stream_ranges, truncation_policy, max_output_tokens,
            collector_complete: buffer.pending_output().map(|report| report.output_is_exact()),
            quiet_on_success: false,
            process_id: None, session_capabilities: process.shutdown_status().map(|_| process.session_capabilities(entry.tty)), exit_code, process_exited: true,
            search_no_match: entry.search_exit_one_is_no_match && exit_code == Some(1),
            search_scope: entry.search_scope.clone(),
            hook_command: None, tool_cwd: None, raw_output_artifact: artifact, repair_notice: None,
            validation_receipt_id: None,
            criterion_evidence: None,
            pending_deferred_completions: Vec::new(),
        };
        buffer.acknowledge_pending_output();
        store.remove(process_id);
        process.attach_native_validation_proof(&mut response);
        store.remember_finished(process_id, &response);
        Some(response)
    }


    pub(super) async fn refresh_process_state(
        &self,
        process_id: u32,
        expected_process: &Arc<UnifiedExecProcess>,
    ) -> ProcessStatus {
        // Inspect pending bytes before the store lock, then recheck identity.
        // Only acknowledgement can retire the entry and publish its replay.
        let drained = if expected_process.has_exited() && expected_process.output_is_closed() {
            let handles = expected_process.output_handles();
            handles
                .output_buffer
                .try_lock()
                .is_ok_and(|buffer| Self::process_can_retire(expected_process, &buffer))
        } else {
            false
        };
        let store = self.process_store.lock().await;
        let Some(entry) = store.processes.get(&process_id) else {
            return ProcessStatus::Unknown;
        };
        if !Arc::ptr_eq(&entry.process, expected_process) {
            return ProcessStatus::Unknown;
        }

        let exit_code = entry.process.exit_code();
        if drained {
            ProcessStatus::Exited(exit_code)
        } else if entry.process.has_exited() {
            ProcessStatus::OutputPending(exit_code)
        } else {
            ProcessStatus::Running(exit_code)
        }
    }

    fn process_can_retire(process: &UnifiedExecProcess, buffer: &HeadTailBuffer) -> bool {
        process.terminal_output_is_ready() && !buffer.has_unreported_output()
    }
}
