mod identity;
use codex_code_mode::command_outcome::{CommandExit, CommandOutcome, ExecutionState};

use codex_protocol::protocol::ToolExecutionId;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use tokio::sync::Mutex;
use crate::tools::command_output_artifact::RawOutputArtifact;
use crate::tools::context::BoundSearch;

pub(crate) use identity::CommandAttemptKey;
use identity::CommandRepositoryState;

const MAX_TRACKED_COMMANDS: usize = 128;
const MAX_RETAINED_STREAM_BYTES: usize = 4 * crate::unified_exec::UNIFIED_EXEC_OUTPUT_MAX_BYTES;
static NEXT_COMMAND_EXECUTION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(crate) struct CommandExecutionId(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompletionApplyResult {
    Applied,
    AlreadyApplied,
    Stale,
    Missing,
}

#[derive(Debug, Clone)]
pub(crate) struct RunningCommand {
    pub(crate) execution_id: CommandExecutionId,
    pub(crate) incarnation: uuid::Uuid,
    pub(crate) parent_tool_execution_id: ToolExecutionId,
    pub(crate) key: CommandAttemptKey,
    pub(crate) artifact: RawOutputArtifact,
    completed_exit_code: Option<i32>,
    exit_observed: bool,
    terminal_facts: Option<CommandTerminalFacts>,
    search_scope: Option<Arc<BoundSearch>>,
}

#[derive(Debug, Clone)]
struct CommandTerminalFacts {
    command: CommandOutcome,
    shutdown: crate::unified_exec::ShutdownReceipt,
    failure_cause: Option<String>,
    sandbox_denied: bool,
    sampling_signal: Option<serde_json::Value>,
}
impl CommandTerminalFacts {
    fn current(&self) -> (CommandOutcome, Option<String>) {
        let (shutdown, failure) = self.shutdown.snapshot();
        let mut current = self.command;
        current.shutdown = shutdown.or(current.shutdown);
        current.failure |= failure.is_some();
        if current.shutdown.is_some() || current.failure {
            current.result = None;
        }
        (current, failure)
    }
}

#[derive(Debug, Clone)]
struct PendingCommandCompletion {
    process_id: u32,
    command: RunningCommand,
}

#[derive(Debug, Clone)]
struct CommandCompletionReceipt {
    parent_tool_execution_id: ToolExecutionId,
    process_id: u32,
    incarnation: uuid::Uuid,
    exit_code: Option<i32>,
    exit_observed: bool,
    local_cwd: Option<PathBuf>,
    artifact: RawOutputArtifact,
    terminal_facts: Option<CommandTerminalFacts>,
    search_scope: Option<Arc<BoundSearch>>,
}

#[derive(Default)]
struct CommandProcessState {
    running: HashMap<u32, RunningCommand>,
    pending_by_execution_id: HashMap<CommandExecutionId, PendingCommandCompletion>,
    completion_receipts: HashMap<CommandExecutionId, CommandCompletionReceipt>,
    completion_receipt_order: VecDeque<CommandExecutionId>,
    terminal_streams: HashMap<CommandExecutionId, Arc<[String; 2]>>,
    terminal_stream_order: VecDeque<CommandExecutionId>,
    terminal_stream_bytes: usize,
}

struct CommandObservationMut<'a> {
    execution_id: CommandExecutionId,
    terminal_facts: &'a mut Option<CommandTerminalFacts>,
    artifact: &'a mut RawOutputArtifact,
}

impl CommandObservationMut<'_> {
    fn update_artifact(self, incoming: RawOutputArtifact) {
        use RawOutputArtifact::{Empty, Failed, Pending, Stored};
        // Polls snapshot the writer before entering the ledger. A delayed
        // poll cannot demote EOF, a capture failure, or a later live prefix.
        let publish = match &incoming {
            Pending { .. } => false,
            Empty | Failed { .. } | Stored { finalized: true, .. } => true,
            Stored { id, bytes, truncated, ceiling_gap, finalized: false, .. } => match &*self.artifact {
                Pending { .. } => true,
                Stored {
                    id: previous_id, bytes: previous_bytes, truncated: previous_truncated,
                    ceiling_gap: previous_gap, finalized: false, ..
                } => id == previous_id && bytes >= previous_bytes
                    && (!*previous_truncated || *truncated)
                    && previous_gap.is_none_or(|old| ceiling_gap.is_some_and(|new| {
                        new.omitted_bytes >= old.omitted_bytes && (!old.other_loss || new.other_loss)
                    })),
                Empty | Failed { .. } | Stored { finalized: true, .. } => false,
            },
        };
        if publish {
            *self.artifact = incoming;
        }
    }
}

impl CommandProcessState {
    // The watcher can publish before or after exit and retirement. Terminal
    // facts and validation signals also require the spawning tool identity.
    fn observation_mut(
        &mut self,
        process_id: u32,
        incarnation: uuid::Uuid,
        parent: Option<&str>,
    ) -> Option<CommandObservationMut<'_>> {
        let matches = |created: uuid::Uuid, owner: &ToolExecutionId| {
            created == incarnation && parent.is_none_or(|id| owner.0 == id)
        };
        let command = self.running.get_mut(&process_id)
            .filter(|running| matches(running.incarnation, &running.parent_tool_execution_id))
            .or_else(|| self.pending_by_execution_id.values_mut()
                .find(|pending| pending.process_id == process_id && matches(
                    pending.command.incarnation, &pending.command.parent_tool_execution_id,
                ))
                .map(|pending| &mut pending.command));
        if let Some(command) = command {
            return Some(CommandObservationMut {
                execution_id: command.execution_id,
                terminal_facts: &mut command.terminal_facts,
                artifact: &mut command.artifact,
            });
        }
        let (id, receipt) = self.completion_receipts.iter_mut().find(|(_, receipt)| {
            receipt.process_id == process_id
                && matches(receipt.incarnation, &receipt.parent_tool_execution_id)
        })?;
        Some(CommandObservationMut {
            execution_id: *id,
            terminal_facts: &mut receipt.terminal_facts,
            artifact: &mut receipt.artifact,
        })
    }

    fn retain_exact_streams(&mut self, execution_id: CommandExecutionId, streams: [String; 2]) {
        let bytes = streams[0].len() + streams[1].len();
        if self.terminal_streams.contains_key(&execution_id) || bytes > MAX_RETAINED_STREAM_BYTES {
            return;
        }
        while self.terminal_stream_bytes + bytes > MAX_RETAINED_STREAM_BYTES
            || self.terminal_stream_order.len() >= MAX_TRACKED_COMMANDS
        {
            let Some(oldest) = self.terminal_stream_order.pop_front() else { break };
            self.remove_exact_streams(oldest);
        }
        self.terminal_stream_bytes += bytes;
        self.terminal_streams.insert(execution_id, Arc::new(streams));
        self.terminal_stream_order.push_back(execution_id);
    }

    fn remove_exact_streams(&mut self, execution_id: CommandExecutionId) {
        if let Some(streams) = self.terminal_streams.remove(&execution_id) {
            self.terminal_stream_bytes -= streams[0].len() + streams[1].len();
        }
    }
}

#[derive(Default)]
struct CommandExecutionState {
    process: CommandProcessState,
    repository: CommandRepositoryState,
}

pub(crate) struct CommandExecutionLedger {
    state: Mutex<CommandExecutionState>,
    workspace_identity_refresh: tokio::sync::Semaphore,
    workspace_cwd: PathBuf,
    workspace_cache: Arc<crate::git_workspace::GitWorkspaceCache>,
}

impl CommandExecutionLedger {
    pub(crate) fn allocate_execution_id(&self) -> CommandExecutionId {
        CommandExecutionId(NEXT_COMMAND_EXECUTION_ID.fetch_add(1, Ordering::Relaxed))
    }

    pub(crate) fn new(
        cwd: &Path,
        workspace_cache: Arc<crate::git_workspace::GitWorkspaceCache>,
    ) -> Self {
        Self {
            state: Mutex::new(CommandExecutionState::default()),
            workspace_identity_refresh: tokio::sync::Semaphore::new(/*permits*/ 1),
            workspace_cwd: cwd.to_path_buf(),
            workspace_cache,
        }
    }

    /// Enrich the existing identity even when an exit-only watcher got there
    /// first. A later failure must never be overwritten by a weaker success.
    pub(crate) async fn record_terminal_facts(
        &self,
        (process_id, parent, incarnation): (u32, &str, uuid::Uuid),
        command: CommandOutcome,
        shutdown: crate::unified_exec::ShutdownReceipt,
        metadata: &codex_protocol::items::CommandExecutionOutputMetadata,
        exact_streams: Option<[String; 2]>,
    ) {
        let mut facts = CommandTerminalFacts {
            command,
            shutdown,
            sandbox_denied: metadata.sandbox_denied == Some(true),
            failure_cause: metadata.failure_cause.as_deref().map(|cause| cause.chars().take(2048).collect()),
            sampling_signal: None,
        };
        let mut state = self.state.lock().await;
        let process = &mut state.process;
        if let Some(CommandObservationMut { execution_id, terminal_facts: slot, .. }) =
            process.observation_mut(process_id, incarnation, Some(parent))
        {
            if let Some(previous) = slot.as_ref() {
                facts.command.exited |= previous.command.exited;
                if previous.command.drained == Some(true) {
                    facts.command.drained = Some(true);
                }
                facts.command.shutdown = facts.command.shutdown.or(previous.command.shutdown);
                facts.sandbox_denied |= previous.sandbox_denied;
                facts.sampling_signal = previous.sampling_signal.clone();
                // Exit-only and duplicate observers must not erase a known
                // late failure merely because they have no diagnostic of their own.
                facts.failure_cause = facts
                    .failure_cause
                    .or_else(|| previous.failure_cause.clone());
                if facts.command.exit == CommandExit::Unknown {
                    facts.command.exit = previous.command.exit;
                }
                facts.command.failure |= previous.command.failure
                    || previous.command.success() == Some(false);
                facts.command.result = facts.command.result.or(previous.command.result);
            }
            if facts.sandbox_denied || facts.failure_cause.is_some() {
                facts.command.failure = true;
                facts.command.result = None;
            }
            *slot = Some(facts);
            if command.exited && command.drained == Some(true) && let Some(streams) = exact_streams {
                process.retain_exact_streams(execution_id, streams);
            }
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn track_running_process_with_execution_id(
        &self,
        execution_id: CommandExecutionId,
        parent_tool_execution_id: ToolExecutionId,
        process_id: u32,
        key: CommandAttemptKey,
        artifact: RawOutputArtifact,
        incarnation: uuid::Uuid,
        search_scope: Option<Arc<BoundSearch>>,
    ) -> Result<(), String> {
        let mut state = self.state.lock().await;
        debug_assert_command_execution_invariants(&state);
        if state.process.running.contains_key(&process_id) {
            tracing::error!(process_id, "refusing to replace live command bookkeeping");
            return Err(format!(
                "process id {process_id} already has live command bookkeeping"
            ));
        }
        // A reused transport ID must not recover an earlier execution's result.
        state
            .process
            .completion_receipts
            .retain(|_, receipt| receipt.process_id != process_id);
        let retained = state
            .process
            .completion_receipts
            .keys()
            .copied()
            .collect::<HashSet<_>>();
        state
            .process
            .completion_receipt_order
            .retain(|id| retained.contains(id));
        state.process.running.insert(
            process_id,
            RunningCommand {
                execution_id,
                incarnation,
                parent_tool_execution_id,
                key,
                artifact,
                completed_exit_code: None,
                exit_observed: false,
                terminal_facts: None,
                search_scope,
            },
        );
        debug_assert_command_execution_invariants(&state);
        Ok(())
    }

    pub(crate) async fn running_process(&self, process_id: u32) -> Option<RunningCommand> {
        self.state
            .lock()
            .await
            .process
            .running
            .get(&process_id)
            .cloned()
    }

    /// Diagnostic context survives watcher completion, but never an incarnation
    /// change or eviction of the existing bounded completion receipt.
    pub(crate) async fn process_local_cwd(
        &self,
        process_id: u32,
        incarnation: uuid::Uuid,
    ) -> Option<PathBuf> {
        let state = self.state.lock().await;
        if let Some(running) = state.process.running.get(&process_id) {
            return (running.incarnation == incarnation).then(|| running.key.local_cwd()).flatten();
        }
        if let Some(pending) = state.process.pending_by_execution_id.values()
            .find(|pending| pending.process_id == process_id)
        {
            return (pending.command.incarnation == incarnation)
                .then(|| pending.command.key.local_cwd()).flatten();
        }
        state.process.completion_receipt_order.iter().rev()
            .filter_map(|id| state.process.completion_receipts.get(id))
            .find(|receipt| receipt.process_id == process_id && receipt.incarnation == incarnation)
            .and_then(|receipt| receipt.local_cwd.clone())
    }

    pub(crate) async fn observed_verdict(&self, id: u32, incarnation: uuid::Uuid) -> Option<bool> {
        let mut state = self.state.lock().await;
        let observation = state.process.observation_mut(id, incarnation, None)?;
        observation.terminal_facts.as_ref()?.current().0.success()
    }

    pub(crate) async fn completed_process_result(
        &self,
        process_id: u32,
        incarnation: uuid::Uuid,
    ) -> Option<serde_json::Value> {
        self.completed_process_result_with_streams(process_id, incarnation, false).await
    }

    pub(crate) async fn completed_process_result_with_streams(
        &self,
        process_id: u32,
        incarnation: uuid::Uuid,
        recover_streams: bool,
    ) -> Option<serde_json::Value> {
        let state = self.state.lock().await;
        if state.process.running.get(&process_id).is_some_and(|command| command.incarnation == incarnation) {
            return None;
        }
        let (execution_id, parent, exit_code, exit_observed, artifact, facts, search_scope) = if let Some(pending) = state
            .process
            .pending_by_execution_id
            .values()
            .find(|pending| pending.process_id == process_id && pending.command.incarnation == incarnation)
        {
            (
                pending.command.execution_id,
                &pending.command.parent_tool_execution_id,
                pending.command.completed_exit_code,
                pending.command.exit_observed,
                &pending.command.artifact,
                pending.command.terminal_facts.as_ref(),
                pending.command.search_scope.clone(),
            )
        } else {
            let receipt = state
                .process
                .completion_receipt_order
                .iter()
                .rev()
                .filter_map(|id| state.process.completion_receipts.get(id).map(|receipt| (*id, receipt)))
                .find(|(_, receipt)| receipt.process_id == process_id && receipt.incarnation == incarnation)?;
            let (execution_id, receipt) = receipt;
            (
                execution_id,
                &receipt.parent_tool_execution_id,
                receipt.exit_code,
                receipt.exit_observed,
                &receipt.artifact,
                receipt.terminal_facts.as_ref(),
                receipt.search_scope.clone(),
            )
        };
        let (command, late_failure) = facts.map(CommandTerminalFacts::current)
            .map(|(command, failure)| (Some(command), failure)).unwrap_or_default();
        let process_exited = exit_observed || facts.is_some_and(|facts| facts.command.exited);
        let (artifact_id, bytes, error) = artifact.model_projection();
        let output_reference = RawOutputArtifact::output_reference(Some(artifact));
        let retention_limit = artifact.retention_limit();
        let mut result = serde_json::json!({
            "output_reference": output_reference,
            "polled_session_id": process_id, "incarnation": incarnation,
            "completion_provenance": {
                "source": "command_execution_ledger",
                "execution_id": execution_id.0,
                "parent_tool_execution_id": parent,
            },
            "execution_state": ExecutionState::observed(process_exited, false),
            "process_exited": process_exited,
            "output_drained": facts.and_then(|facts| facts.command.drained),
            "exit_code": exit_code,
            "output": "", "output_complete": false, "output_reduced": true,
            "raw_output_artifact_retention_limit_hit": retention_limit.is_some(),
            "raw_output_artifact_retention_limit_reason": retention_limit,
            "completion_recovered": true,
            "success": command.and_then(CommandOutcome::success),
            "shutdown": command.and_then(|facts| facts.shutdown),
            "search_no_match": command.is_some_and(|facts| facts.exit == CommandExit::SearchMiss
                && facts.success() == Some(true)),
            "outcome": command.and_then(|facts| facts.result),
            "error": facts.and_then(|facts| facts.failure_cause.as_deref()).or(late_failure.as_deref()).or_else(|| {
                facts.is_none().then_some("Terminal outcome details were not retained; do not infer successful execution from the exit code or replay the command.")
            }),
            "terminal_facts_available": facts.is_some(),
            "retained_artifact_complete": process_exited && output_reference["capture_complete"] == true,
            "notice": "Retained process receipt, not a live control handle. Retirement alone does not establish exit or complete output capture. Output is not replayed; use the retained output reference. Do not restart the command.",
        });
        if facts.is_some_and(|facts| facts.sandbox_denied) {
            result["tool_failure"] = serde_json::json!(crate::tools::context::executor_sandbox_denial_failure());
        }
        if let Some(signal) = facts.and_then(|facts| facts.sampling_signal.as_ref()) {
            let mut signal = signal.clone();
            if let Some(facts) = command.filter(|facts| facts.shutdown.is_some() || facts.failure) {
                signal["collected_command_passed"] = serde_json::json!(facts.validation_passed());
                let outcome = crate::session::turn_execution::SamplingToolOutcomeKind::from_control_success(
                    facts.control_succeeded(),
                );
                signal["outcome"] = outcome.as_str().into();
            }
            result["_sampling_request_signal"] = signal;
        }
        if let Some(id) = artifact_id {
            result["raw_output_artifact_id"] = id.to_string().into();
        }
        if let Some(bytes) = bytes {
            result["raw_output_artifact_bytes"] = bytes.into();
        }
        if let Some(error) = error {
            result["raw_output_artifact_error"] = error.into();
        }
        if let (Some(id), Some(bytes)) = (artifact_id, bytes) {
            let selector = serde_json::json!({"kind":"bytes", "start":0, "end":bytes.min(4096)});
            result["recovery"] = serde_json::json!({"tool":"read_tool_output", "arguments": {
                "artifact_id":id.to_string(), "selectors":[selector]
            }});
            result["recovery_selector"] = selector;
        }
        let streams = if recover_streams && process_exited
            && facts.is_some_and(|facts| facts.command.drained == Some(true))
        {
            state.process.terminal_streams.get(&execution_id).cloned()
        } else {
            None
        };
        // Copy into the response after releasing the command ledger lock.
        drop(state);
        if let Some(streams) = streams {
            let [stdout, stderr] = streams.as_ref();
            result["stdout"] = serde_json::json!(stdout);
            result["stderr"] = serde_json::json!(stderr);
            result["stream_ranges"] = serde_json::json!([0..stdout.len(), 0..stderr.len()]);
            result["stream_chunks_complete"] = true.into();
            result["streams_complete"] = true.into();
            if exit_code == Some(2) && result["success"] == false && result["error"].is_null()
                && result.get("tool_failure").is_none()
                && let Some(scope) = search_scope
                && let Some(diagnostic) = scope.diagnostic(stdout, stderr)
            {
                result["mixed_search"] = diagnostic;
            }
        }
        Some(result)
    }

    pub(crate) async fn retain_terminal_validation_signal(
        &self, process_id: u32, parent: &str, incarnation: uuid::Uuid,
        signal: serde_json::Value,
    ) {
        let mut state = self.state.lock().await;
        if let Some(observation) = state.process.observation_mut(process_id, incarnation, Some(parent))
            && let Some(facts) = observation.terminal_facts.as_mut()
        {
            facts.sampling_signal = Some(signal);
        }
    }

    pub(crate) async fn process_execution_identity(
        &self,
        process_id: u32,
    ) -> Option<(CommandExecutionId, ToolExecutionId)> {
        let state = self.state.lock().await;
        state
            .process
            .running
            .get(&process_id)
            .map(|running| {
                (
                    running.execution_id,
                    running.parent_tool_execution_id.clone(),
                )
            })
            .or_else(|| {
                state
                    .process
                    .pending_by_execution_id
                    .iter()
                    .find(|(_, pending)| pending.process_id == process_id)
                    .map(|(execution_id, pending)| {
                        (
                            *execution_id,
                            pending.command.parent_tool_execution_id.clone(),
                        )
                    })
            })
    }

    pub(crate) async fn update_running_artifact(
        &self,
        process_id: u32,
        incarnation: uuid::Uuid,
        artifact: RawOutputArtifact,
    ) {
        let mut state = self.state.lock().await;
        debug_assert_command_execution_invariants(&state);
        if let Some(observation) = state.process.observation_mut(process_id, incarnation, None) {
            observation.update_artifact(artifact);
        }
        debug_assert_command_execution_invariants(&state);
    }

    pub(crate) async fn mark_process_exited(
        &self,
        process_id: u32,
        execution_id: CommandExecutionId,
        parent_tool_execution_id: &ToolExecutionId,
        exit_code: impl Into<Option<i32>>,
    ) -> CompletionApplyResult {
        let exit_code = exit_code.into();
        {
            let mut state = self.state.lock().await;
            debug_assert_command_execution_invariants(&state);
            if let Some(receipt) = state.process.completion_receipts.get_mut(&execution_id) {
                if receipt.process_id != process_id
                    || &receipt.parent_tool_execution_id != parent_tool_execution_id
                {
                    return CompletionApplyResult::Stale;
                }
                receipt.exit_observed = true;
                if receipt.exit_code.is_none() && exit_code.is_some() {
                    receipt.exit_code = exit_code;
                    return CompletionApplyResult::Applied;
                }
                return CompletionApplyResult::AlreadyApplied;
            }
            if let Some(pending) = state.process.pending_by_execution_id.get_mut(&execution_id) {
                if pending.process_id != process_id
                    || &pending.command.parent_tool_execution_id != parent_tool_execution_id
                {
                    return CompletionApplyResult::Stale;
                }
                if pending.command.completed_exit_code.is_none()
                    && let Some(code) = exit_code
                {
                    pending.command.completed_exit_code = Some(code);
                    return CompletionApplyResult::Applied;
                }
                return CompletionApplyResult::AlreadyApplied;
            }
            let Some(live) = state.process.running.get(&process_id) else {
                return if state
                    .process
                    .pending_by_execution_id
                    .values()
                    .any(|pending| pending.process_id == process_id)
                {
                    CompletionApplyResult::Stale
                } else {
                    CompletionApplyResult::Missing
                };
            };
            if live.execution_id != execution_id
                || &live.parent_tool_execution_id != parent_tool_execution_id
            {
                return CompletionApplyResult::Stale;
            }
            let Some(mut running) = state.process.running.remove(&process_id) else {
                return CompletionApplyResult::Missing;
            };
            running.completed_exit_code = exit_code;
            running.exit_observed = true;
            state.process.pending_by_execution_id.insert(
                execution_id,
                PendingCommandCompletion {
                    process_id,
                    command: running,
                },
            );
            debug_assert_command_execution_invariants(&state);
        }
        CompletionApplyResult::Applied
    }

    pub(crate) async fn retire_completed_process(
        &self,
        execution_id: CommandExecutionId,
        parent_tool_execution_id: &ToolExecutionId,
    ) -> CompletionApplyResult {
        let mut state = self.state.lock().await;
        debug_assert_command_execution_invariants(&state);
        if let Some(receipt) = state.process.completion_receipts.get(&execution_id) {
            return if &receipt.parent_tool_execution_id == parent_tool_execution_id {
                CompletionApplyResult::AlreadyApplied
            } else {
                CompletionApplyResult::Stale
            };
        }
        let Some(pending) = state.process.pending_by_execution_id.get(&execution_id) else {
            return CompletionApplyResult::Missing;
        };
        if &pending.command.parent_tool_execution_id != parent_tool_execution_id {
            return CompletionApplyResult::Stale;
        }
        let Some(pending) = state.process.pending_by_execution_id.remove(&execution_id) else {
            return CompletionApplyResult::Missing;
        };
        insert_completion_receipt(
            &mut state,
            execution_id,
            pending.process_id,
            pending.command,
        );
        debug_assert_command_execution_invariants(&state);
        CompletionApplyResult::Applied
    }


    pub(crate) async fn finish_running_process_with_execution_id(
        &self,
        process_id: u32,
        execution_id: CommandExecutionId,
        parent_tool_execution_id: &ToolExecutionId,
        exit_code: Option<i32>,
    ) -> CompletionApplyResult {
        let mut state = self.state.lock().await;
        debug_assert_command_execution_invariants(&state);
        if let Some(receipt) = state.process.completion_receipts.get_mut(&execution_id) {
            if receipt.process_id != process_id
                || &receipt.parent_tool_execution_id != parent_tool_execution_id
            {
                return CompletionApplyResult::Stale;
            }
            if receipt.exit_code.is_none() && exit_code.is_some() {
                receipt.exit_code = exit_code;
                receipt.exit_observed = true;
                return CompletionApplyResult::Applied;
            }
            return CompletionApplyResult::AlreadyApplied;
        }
        if state
            .process
            .running
            .get(&process_id)
            .is_some_and(|running| {
                running.execution_id != execution_id
                    || &running.parent_tool_execution_id != parent_tool_execution_id
            })
        {
            return CompletionApplyResult::Stale;
        }
        if let Some(mut running) = state.process.running.remove(&process_id) {
            if running.completed_exit_code.is_none()
                && let Some(exit_code) = exit_code
            {
                running.completed_exit_code = Some(exit_code);
                running.exit_observed = true;
            }
            insert_completion_receipt(&mut state, execution_id, process_id, running);
        } else if let Some(pending) = state.process.pending_by_execution_id.get(&execution_id) {
            if pending.process_id != process_id
                || &pending.command.parent_tool_execution_id != parent_tool_execution_id
            {
                return CompletionApplyResult::Stale;
            }
            let Some(mut pending) = state.process.pending_by_execution_id.remove(&execution_id) else {
                return CompletionApplyResult::Missing;
            };
            if pending.command.completed_exit_code.is_none()
                && let Some(code) = exit_code
            {
                pending.command.completed_exit_code = Some(code);
                pending.command.exit_observed = true;
            }
            insert_completion_receipt(
                &mut state,
                execution_id,
                pending.process_id,
                pending.command,
            );
        } else {
            return CompletionApplyResult::Missing;
        }
        debug_assert_command_execution_invariants(&state);
        CompletionApplyResult::Applied
    }



}

fn insert_completion_receipt(
    state: &mut CommandExecutionState,
    execution_id: CommandExecutionId,
    process_id: u32,
    command: RunningCommand,
) {
    if state
        .process
        .completion_receipts
        .contains_key(&execution_id)
    {
        return;
    }
    state.process.completion_receipts.insert(
        execution_id,
        CommandCompletionReceipt {
            local_cwd: command.key.local_cwd(),
            parent_tool_execution_id: command.parent_tool_execution_id,
            process_id,
            incarnation: command.incarnation,
            exit_code: command.completed_exit_code,
            exit_observed: command.exit_observed,
            artifact: command.artifact,
            terminal_facts: command.terminal_facts,
            search_scope: command.search_scope,
        },
    );
    state
        .process
        .completion_receipt_order
        .push_back(execution_id);
    while state.process.completion_receipt_order.len() > MAX_TRACKED_COMMANDS {
        if let Some(oldest) = state.process.completion_receipt_order.pop_front() {
            state.process.completion_receipts.remove(&oldest);
            state.process.remove_exact_streams(oldest);
            state.process.terminal_stream_order.retain(|id| *id != oldest);
        }
    }
}

fn debug_assert_command_execution_invariants(state: &CommandExecutionState) {
    debug_assert!(state.process.running.values().all(|running| {
        running.completed_exit_code.is_none()
            && !state
                .process
                .pending_by_execution_id
                .contains_key(&running.execution_id)
            && !state
                .process
                .completion_receipts
                .contains_key(&running.execution_id)
    }));
    debug_assert!(
        state
            .process
            .pending_by_execution_id
            .iter()
            .all(|(execution_id, pending)| {
                pending.command.execution_id == *execution_id
                    && !state.process.completion_receipts.contains_key(execution_id)
                    && state
                        .process
                        .running
                        .values()
                        .all(|running| running.execution_id != *execution_id)
            })
    );
    debug_assert!(
        state
            .process
            .completion_receipt_order
            .iter()
            .all(|execution_id| {
                state.process.completion_receipts.contains_key(execution_id)
                    && !state
                        .process
                        .pending_by_execution_id
                        .contains_key(execution_id)
                    && state
                        .process
                        .running
                        .values()
                        .all(|running| running.execution_id != *execution_id)
            })
    );
}
