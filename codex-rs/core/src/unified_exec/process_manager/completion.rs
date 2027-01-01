//! Owns the response of one process: its process facts, terminal completion, output acknowledgement and retirement.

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
use super::failure_handback_bound;
use tokio::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

const COMPLETION_BOOKKEEPING_PENDING: &str =
    "Process exited; completion bookkeeping is pending. Poll the retained session; do not rerun the command.";

/// What a response takes from the process itself, and nothing collected yet.
/// Each path adds what it collected and whether a handle remains.
#[allow(clippy::too_many_arguments)]
pub(super) fn process_response(
    process: &UnifiedExecProcess,
    event_call_id: String,
    wall_time: Duration,
    truncation_policy: codex_utils_output_truncation::TruncationPolicy,
    max_output_tokens: Option<usize>,
    exit_code: Option<i32>,
    process_exited: bool,
    // Exit 1 of a search means that it found nothing.
    classified_search: bool,
) -> ExecCommandToolOutput {
    ExecCommandToolOutput {
        environment_receipt: process.environment_receipt(),
        checks: process.checks().cloned(),
        event_call_id,
        chunk_id: generate_chunk_id(),
        wall_time,
        truncation_policy,
        max_output_tokens,
        exit_code,
        process_exited,
        search_no_match: classified_search && exit_code == Some(1) && process.search_missed(),
        process_id: None,
        session_capabilities: None,
        search_scope: None,
        process_output: None,
        error: None,
        raw_output: Vec::new(),
        output_ranges: None,
        collector_complete: None,
        stream_ranges: None,
        stream_chunks: None,
        original_token_count: None,
        hook_command: None,
        tool_cwd: None,
        raw_output_artifact: None,
        repair_notice: exit_code.filter(|_| process_exited)
            .and_then(|exit| crate::unified_exec::hidden_failure::notice(process, exit)),
        end_publication: None,
        pending_deferred_completions: Vec::new(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CompletionObservation {
    Unobserved,
    Settled,
}

pub(super) async fn finish_exited_process_result(
    process: Option<&Arc<UnifiedExecProcess>>,
    mut result: Result<ExecCommandToolOutput, UnifiedExecError>,
    duration: Duration,
    hard_deadline: Option<Instant>,
) -> (Result<ExecCommandToolOutput, UnifiedExecError>, CompletionObservation) {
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
                            let notice = COMPLETION_BOOKKEEPING_PENDING;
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
                        return (result, CompletionObservation::Unobserved);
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
                    Err(_) => return (result, CompletionObservation::Unobserved),
                }
            }
        };
        if let Err(message) = completion {
            let observed = result.ok().map(Box::new);
            return (Err(UnifiedExecError::ToolHistoryPersistence {
                message,
                exit_code: process.exit_code(),
                duration,
                event_call_id: observed.as_ref().map(|response| response.event_call_id.clone()),
                output: observed,
            }), CompletionObservation::Settled);
        }
        return (result, CompletionObservation::Settled);
    }
    (result, CompletionObservation::Unobserved)
}

impl UnifiedExecProcessManager {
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
        let (mut result, completion) =
            finish_exited_process_result(Some(process), Ok(response), duration, Some(deadline)).await;
        let response = match &mut result {
            Ok(response) => response,
            Err(UnifiedExecError::ToolHistoryPersistence { message, output: Some(output), .. }) => {
                output.error = Some(message.clone());
                output.as_mut()
            }
            Err(_) => return result,
        };
        if !observed
            // A watcher can settle immediately after the wait times out.
            // Do not acknowledge or retire an exited response whose own
            // publication result we did not read, even if it is ready now.
            || (response.process_exited && completion == CompletionObservation::Unobserved)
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
                response.collector_complete = buffer.pending_output().map(HeadTailBuffer::output_is_exact);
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
        // Shutdown can race the preceding observation. Preserve its cause
        // on both the returned response and the replay committed below.
        if response.error.is_none() && process.shutdown_status().is_some() {
            response.error = process.failure_message();
        }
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
            response.process_id = None;
            response.session_capabilities = process.shutdown_status().map(|_| process.session_capabilities(tty));
            response.process_output = terminal_output;
            store.retire(id, response);
        }
    }

    /// What a live command printed last. Nothing is collected or acknowledged.
    pub(crate) fn peek_latest_output(&self, process_id: u32, incarnation: Uuid, max_bytes: usize) -> Option<String> {
        let store = self.process_store.try_lock().ok()?;
        let entry = store.processes.get(&process_id).filter(|entry| entry.process.incarnation() == incarnation)?;
        entry.process.latest_output(max_bytes)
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
            let mut store = self.process_store.try_lock().ok()?;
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
                let finished = store.finished.iter_mut().find(|finished| finished.id == process_id)?;
                finished.announced = true;
                // Replay the lifecycle facts without re-delivering consumed
                // output; the finished cache already cleared those ranges.
                let mut response = finished.response.clone();
                response.truncation_policy = truncation_policy;
                response.max_output_tokens = max_output_tokens;
                return Some(response);
            }
        };
        let process = &entry.process;
        if process.search_is_open() {
            return None;
        }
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
        let response = ExecCommandToolOutput {
            stream_chunks: snapshot.stream_chunks(stream_ranges.as_ref()),
            process_output: Some(snapshot), error: process.failure_message(),
            original_token_count: Some(approx_token_count(&String::from_utf8_lossy(&raw_output))),
            raw_output, output_ranges, stream_ranges,
            collector_complete: buffer.pending_output().map(HeadTailBuffer::output_is_exact),
            session_capabilities: process.shutdown_status().map(|_| process.session_capabilities(entry.tty)),
            search_scope: entry.search_scope.clone(),
            raw_output_artifact: artifact,
            ..process_response(
                process,
                entry.call_id,
                wall_time,
                truncation_policy,
                max_output_tokens,
                exit_code,
                /*process_exited*/ true,
                entry.search_exit_one_is_no_match,
            )
        };
        buffer.acknowledge_pending_output();
        store.retire(process_id, &response);
        if let Some(finished) = store.finished.back_mut() {
            finished.announced = true;
        }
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

    pub(super) fn process_can_retire(process: &UnifiedExecProcess, buffer: &HeadTailBuffer) -> bool {
        process.terminal_output_is_ready() && !buffer.has_unreported_output()
    }
}

pub(super) enum ProcessStatus {
    Running(Option<i32>),
    OutputPending(Option<i32>),
    Exited(Option<i32>),
    Unknown,
}

impl ProcessStatus {
    /// Output pending and fully drained both prove exit. Neither releases
    /// the registered handle; acknowledgement owns that transition.
    pub(super) fn observed_exit(self) -> Option<(Option<i32>, bool)> {
        match self {
            Self::Running(code) => Some((code, false)),
            Self::OutputPending(code) | Self::Exited(code) => Some((code, true)),
            Self::Unknown => None,
        }
    }
}
