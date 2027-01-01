//! Owns which processes are reserved, live or finished under a manager.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Weak;

use codex_utils_path_uri::PathUri;
use tokio::sync::oneshot;

use crate::session::session::Session;
use crate::tools::context::BoundSearch;
use super::errors::UnifiedExecError;
use super::head_tail_buffer;
use super::process::UnifiedExecProcess;
use super::process_ids::ProcessIdHistory;
use super::process_inventory::command_preview;
use super::process_inventory::managed_build_wait::ManagedBuildWaitKey;
use super::process_manager::interaction::WriteStdinRequest;

pub(crate) const MAX_UNIFIED_EXEC_PROCESSES: usize = 64;

#[derive(Default)]
pub(crate) struct ProcessStore {
    pub(super) processes: HashMap<u32, ProcessEntry>,
    pub(super) kept_servers: HashMap<String, super::process_inventory::KeptServer>,
    pub(super) reserved_process_ids: HashSet<u32>,
    pub(super) process_id_history: ProcessIdHistory,
    pub(super) finished: VecDeque<FinishedProcess>,
    // Capacity admitted before launch, not yet transferred to `processes`.
    pub(super) reserved_process_slots: HashSet<u32>,
}

/// The last result of a process that left the store, kept for later polls.
pub(super) struct FinishedProcess {
    pub(super) id: u32,
    pub(super) response: crate::tools::context::ExecCommandToolOutput,
    /// Bytes seen on stdout and stderr, where the result recorded them.
    pub(super) stream_totals: Option<[u64; 2]>,
    /// Names the command to the model. The response has none, so that a replay
    /// cannot run PostToolUse again.
    pub(super) command_preview: Option<String>,
    /// An exec cell's result already told the model how this process ended.
    pub(super) announced: bool,
}

/// Owns a reserved process id and its pre-launch capacity admission until they
/// are atomically transferred into the process store. Dropping the transfer
/// sender wakes the manager's cleanup task, including when the caller is cancelled.
pub(crate) struct ProcessIdReservation {
    process_id: u32,
    pub(super) capacity_reserved: bool,
    transfer_sender: Option<oneshot::Sender<()>>,
}

impl ProcessIdReservation {
    pub(super) fn new(process_id: u32, transfer_sender: oneshot::Sender<()>) -> Self {
        Self {
            process_id,
            capacity_reserved: false,
            transfer_sender: Some(transfer_sender),
        }
    }

    pub(crate) fn process_id(&self) -> u32 {
        self.process_id
    }

    pub(super) fn transfer_to_store(&mut self) {
        if let Some(sender) = self.transfer_sender.take() {
            let _ = sender.send(());
        }
    }
}

impl ProcessStore {
    // This proves identity, not that a live owner or result is still retained.
    pub(super) fn issued_process_incarnation(&self, id: u32) -> Option<uuid::Uuid> {
        self.process_id_history.issued_incarnation(id)
    }

    pub(super) fn release_reservation(&mut self, id: u32) {
        self.kept_servers.retain(|_, server| server.process_id != id);
        self.reserved_process_ids.remove(&id);
        self.reserved_process_slots.remove(&id);
    }

    /// Removes a finished process and keeps `response` for later polls. The caller
    /// decides that it may retire.
    pub(super) fn retire(
        &mut self,
        id: u32,
        response: &crate::tools::context::ExecCommandToolOutput,
    ) {
        let command_preview = self.remove(id).map(|entry| command_preview(&entry.hook_command));
        self.remember_finished(id, response, command_preview);
    }

    fn remember_finished(
        &mut self,
        id: u32,
        response: &crate::tools::context::ExecCommandToolOutput,
        command_preview: Option<String>,
    ) {
        const MAX_FINISHED: usize = 32;
        if self.finished.len() == MAX_FINISHED {
            self.finished.pop_front();
        }
        // Keep cursor bounds and the bounded snapshot for non-consuming literal
        // observers. Ordinary completion replays must not redeliver its streams.
        let stream_totals = response.process_output.as_ref().map(|snapshot| [
            head_tail_buffer::RetainedStream::frozen(&snapshot.stdout, &snapshot.stdout_layout).total() as u64,
            head_tail_buffer::RetainedStream::frozen(&snapshot.stderr, &snapshot.stderr_layout).total() as u64,
        ]).or_else(|| response.stream_ranges.as_ref().map(|ranges| [ranges[0].end, ranges[1].end]));
        // Replays retain the terminal facts and immutable snapshot, not any
        // consumed ranges or payload, and must not run PostToolUse again.
        let response = crate::tools::context::ExecCommandToolOutput {
            search_scope: response.search_scope.clone(),
            environment_receipt: response.environment_receipt.clone(),
            process_output: response.process_output.clone(),
            error: response.error.clone(),
            checks: response.checks.clone(),
            event_call_id: response.event_call_id.clone(),
            chunk_id: response.chunk_id.clone(),
            wall_time: response.wall_time,
            raw_output: Vec::new(),
            output_ranges: None,
            collector_complete: None,
            stream_ranges: None,
            stream_chunks: None,
            truncation_policy: response.truncation_policy,
            max_output_tokens: response.max_output_tokens,
            process_id: response.process_id,
            session_capabilities: response.session_capabilities,
            exit_code: response.exit_code,
            process_exited: response.process_exited,
            search_no_match: response.search_no_match,
            original_token_count: Some(0),
            hook_command: None,
            tool_cwd: response.tool_cwd.clone(),
            raw_output_artifact: response.raw_output_artifact.clone(),
            repair_notice: response.repair_notice.clone(),
            end_publication: response.end_publication,
            pending_deferred_completions: response.pending_deferred_completions.clone(),
        };
        self.finished.push_back(FinishedProcess { id, response, stream_totals, command_preview, announced: false });
        // Bound retained output as well as record count; never retain process
        // handles/tasks just to support an idempotent terminal poll.
        while self.finished.len() > 1
            && self
                .finished
                .iter()
                .map(|FinishedProcess { response: output, .. }| {
                    output.raw_output.len()
                        + output.process_output.as_ref().map_or(0, |snapshot| {
                            snapshot.aggregated_output.len()
                                + snapshot.stdout.len()
                                + snapshot.stderr.len()
                        })
                })
                .sum::<usize>()
                > 8 * 1024 * 1024
        {
            self.finished.pop_front();
        }
    }

    pub(super) fn finished_response(
        &self,
        request: &WriteStdinRequest<'_>,
    ) -> Option<Result<crate::tools::context::ExecCommandToolOutput, UnifiedExecError>> {
        let FinishedProcess { response, .. } = self
            .finished
            .iter()
            .find(|finished| finished.id == request.process_id)?;
        if !request.input.is_empty() {
            return Some(Err(UnifiedExecError::StdinProcessExited {
                process_id: request.process_id,
            }));
        }
        let mut response = response.clone();
        response.truncation_policy = request.truncation_policy;
        response.max_output_tokens = request.max_output_tokens;
        // Somebody asks for a command that has already ended. Its whole output answers that; an
        // empty one would look like a command that printed nothing.
        if let Some(snapshot) = response.process_output.clone().filter(|snapshot| snapshot.output_closed) {
            response.raw_output = snapshot.aggregated_output.clone();
            response.collector_complete = Some(snapshot.aggregated_output_is_exact);
            response.original_token_count = Some(codex_utils_output_truncation::approx_token_count(
                &String::from_utf8_lossy(&response.raw_output),
            ));
            response.recover_terminal_streams();
        }
        Some(Ok(response))
    }

    pub(super) fn occupied_slots(&self) -> usize {
        self.processes.len() + self.reserved_process_slots.len()
    }

    pub(super) fn remove(&mut self, process_id: u32) -> Option<ProcessEntry> {
        self.release_reservation(process_id);
        let entry = self.processes.remove(&process_id)?;
        // A transport ID can never authorize a previous owner's completion.
        // Retirement republishes this owner's result after removal.
        self.finished.retain(|finished| finished.id != process_id);
        Some(entry)
    }
}

#[derive(Clone)]
pub(super) struct ProcessEntry {
    pub(super) search_scope: Option<Arc<BoundSearch>>,
    pub(super) process: Arc<UnifiedExecProcess>,
    pub(super) command_execution_id: crate::tools::command_execution::CommandExecutionId,
    pub(super) parent_tool_execution_id: codex_protocol::protocol::ToolExecutionId,
    pub(super) call_id: String,
    pub(super) parent_call_id: Option<String>,
    pub(super) launch_turn_id: String,
    pub(super) process_id: u32,
    pub(super) cwd: PathUri,
    pub(super) initial_exec_command_active: Arc<std::sync::atomic::AtomicBool>,
    pub(super) hook_command: String,
    /// `PostToolUse` cwd captured at launch. Later polls may run in other turns.
    pub(super) hook_cwd: Option<PathUri>,
    pub(super) search_exit_one_is_no_match: bool,
    pub(super) tty: bool,
    pub(super) managed_build_wait: Option<(ManagedBuildWaitKey, bool)>,
    pub(super) session: Weak<Session>,
    pub(super) last_used: tokio::time::Instant,
}
