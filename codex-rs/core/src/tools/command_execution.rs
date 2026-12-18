use codex_protocol::protocol::ToolExecutionId;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use tokio::sync::Mutex;

use crate::digest_writer::DigestWriter;
use crate::tools::command_output_artifact::RawOutputArtifact;
use crate::tools::context::BoundSearch;

const MAX_TRACKED_COMMANDS: usize = 128;
const MAX_RETAINED_STREAM_BYTES: usize = 4 * crate::unified_exec::UNIFIED_EXEC_OUTPUT_MAX_BYTES;
const COMMAND_FINGERPRINT_VERSION: &str = "v3";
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

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub(crate) struct CommandAttemptKey {
    tool_name: String,
    environment_id: String,
    cwd: String,
    command: Vec<String>,
    execution_context: BTreeMap<String, String>,
    search_no_match_eligible: bool,
}

impl CommandAttemptKey {
    pub(crate) fn local_cwd(&self) -> Option<PathBuf> {
        codex_utils_path_uri::PathUri::parse(&self.cwd)
            .ok()?
            .to_abs_path()
            .ok()
            .map(|path| path.to_path_buf())
    }

    pub(crate) fn new(
        tool_name: &str,
        environment_id: &str,
        cwd: impl Into<String>,
        command: &[String],
    ) -> Self {
        Self {
            tool_name: tool_name.to_string(),
            environment_id: environment_id.to_string(),
            cwd: cwd.into(),
            command: command.to_vec(),
            execution_context: BTreeMap::new(),
            search_no_match_eligible: false,
        }
    }



    pub(crate) fn with_environment_fingerprint(self, fingerprint: &str) -> Self {
        self.with_context_fingerprint("environment", fingerprint)
    }

    pub(crate) fn with_timeout_ms(self, timeout_ms: Option<u64>) -> Self {
        self.with_context_fingerprint("timeout_ms", &timeout_ms)
    }

    pub(crate) fn with_sandbox_context<T: Serialize + ?Sized>(self, context: &T) -> Self {
        self.with_context_fingerprint("sandbox", context)
    }

    pub(crate) fn with_permission_context<T: Serialize + ?Sized>(self, context: &T) -> Self {
        self.with_context_fingerprint("permission", context)
    }

    pub(crate) fn with_input_context<T: Serialize + ?Sized>(self, context: &T) -> Self {
        self.with_context_fingerprint("input", context)
    }

    pub(crate) fn with_runtime_context<T: Serialize + ?Sized>(self, context: &T) -> Self {
        self.with_context_fingerprint("runtime", context)
    }

    pub(crate) fn with_repository_epoch(self, epoch: u64) -> Self {
        self.with_context_fingerprint("repository_epoch", &epoch)
    }

    pub(crate) fn with_workspace_identity(self, identity: Option<&str>) -> Self {
        match identity {
            Some(identity) => self.with_context_fingerprint("workspace_identity", identity),
            None => self,
        }
    }

    pub(crate) fn with_search_no_match_eligibility(mut self, eligible: bool) -> Self {
        self.search_no_match_eligible = eligible;
        self
    }

    pub(crate) fn with_search_environment(mut self, environment: &HashMap<String, String>) -> Self {
        if environment.iter().any(|(key, value)| {
            !value.is_empty()
                && ["RIPGREP_CONFIG_PATH", "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"]
                    .iter().any(|name| key.eq_ignore_ascii_case(name))
        }) {
            self.search_no_match_eligible = false;
        }
        self
    }

    pub(crate) fn is_search_no_match(&self, exit_code: Option<i32>) -> bool {
        exit_code == Some(1) && self.search_no_match_eligible
    }

    pub(crate) fn fingerprint(&self) -> String {
        fingerprint_value(self)
    }

    fn with_context_fingerprint<T: Serialize + ?Sized>(mut self, label: &str, value: &T) -> Self {
        self.execution_context
            .insert(label.to_string(), fingerprint_value(value));
        self
    }
}

fn fingerprint_value<T: Serialize + ?Sized>(value: &T) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"kd4-command-fingerprint\0");
    hasher.update(COMMAND_FINGERPRINT_VERSION.as_bytes());
    hasher.update(b"\0");
    if let Err(error) = serde_json::to_writer(DigestWriter(&mut hasher), value) {
        tracing::warn!(%error, "command fingerprint unavailable; using a distinct identity");
        // A unique value fails open for execution without equating two
        // authorization contexts that could not be serialized.
        return format!(
            "{COMMAND_FINGERPRINT_VERSION}:unavailable:{}",
            uuid::Uuid::new_v4()
        );
    }
    format!(
        "{}:{}",
        COMMAND_FINGERPRINT_VERSION,
        hex::encode(hasher.finalize())
    )
}

fn workspace_identity_hash(identity: &crate::git_workspace::WorkspaceEvidenceIdentity) -> String {
    let bytes = match serde_json::to_vec(identity) {
        Ok(bytes) => bytes,
        Err(error) => unreachable!("workspace evidence identity must serialize: {error}"),
    };
    hex::encode(Sha256::digest(bytes))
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
    process_exited: bool,
    output_drained: bool,
    success: Option<bool>,
    search_no_match: bool,
    outcome: Option<&'static str>,
    failure_cause: Option<String>,
    sandbox_denied: bool,
    sampling_signal: Option<serde_json::Value>,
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

impl CommandProcessState {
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
struct CommandRepositoryState {
    epoch: u64,
    observed_workspace_identity: Option<(u64, crate::git_workspace::WorkspaceEvidenceIdentity)>,
    observed_workspace_identity_hash: Option<(u64, String)>,
    observed_turn_mutation_revisions: HashMap<String, u64>,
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

    /// Invalidate cached command observations without acquiring a workspace
    /// snapshot. The next command admission owns any required fresh capture.
    pub(crate) async fn invalidate_repository_revision(&self, turn_id: &str, mutation_revision: u64) {
        let mut state = self.state.lock().await;
        let previous = state.repository.observed_turn_mutation_revisions
            .entry(turn_id.to_owned()).or_default();
        let delta = mutation_revision.saturating_sub(*previous);
        *previous = (*previous).max(mutation_revision);
        if delta == 0 { return; }
        state.repository.epoch = state.repository.epoch.saturating_add(delta);
        state.repository.observed_workspace_identity = None;
        state.repository.observed_workspace_identity_hash = None;
    }

    pub(crate) async fn observe_repository_revision(
        &self,
        turn_id: &str,
        mutation_revision: u64,
    ) -> u64 {
        self.invalidate_repository_revision(turn_id, mutation_revision).await;
        let epoch = self.state.lock().await.repository.epoch;
        // The semaphore is never closed; if it were, skip this refresh.
        let Ok(_refresh) = self.workspace_identity_refresh.acquire().await else {
            return epoch;
        };
        {
            let state = self.state.lock().await;
            if state.repository.epoch != epoch
                || state.repository.observed_turn_mutation_revisions.get(turn_id)
                    != Some(&mutation_revision)
            {
                return state.repository.epoch;
            }
            if state
                .repository
                .observed_workspace_identity_hash
                .as_ref()
                .is_some_and(|(observed_epoch, _)| *observed_epoch == epoch)
            {
                return epoch;
            }
        }
        let Some(identity) = self
            .workspace_cache
            .command_receipt_workspace_identity(&self.workspace_cwd)
            .await
        else {
            return epoch;
        };
        let identity_hash = workspace_identity_hash(&identity);
        // Filesystem work never holds state, and a retired turn cannot
        // publish a late capture.
        let mut state = self.state.lock().await;
        if state.repository.epoch != epoch
            || state.repository.observed_turn_mutation_revisions.get(turn_id)
                != Some(&mutation_revision)
        {
            return state.repository.epoch;
        }
        state.repository.observed_workspace_identity = Some((epoch, identity));
        state.repository.observed_workspace_identity_hash = Some((epoch, identity_hash));
        epoch
    }

    pub(crate) async fn current_workspace_identity_hash(&self, cwd: &Path) -> Option<String> {
        let command_root = if self.workspace_cwd != cwd {
            {
                let state = self.state.lock().await;
                let (epoch, _) = state.repository.observed_workspace_identity_hash.as_ref()?;
                if *epoch != state.repository.epoch
                    || state.repository.observed_workspace_identity.is_none()
                {
                    return None;
                }
            }
            let cwd = cwd.to_path_buf();
            Some(
                tokio::task::spawn_blocking(move || {
                    codex_git_utils::get_git_repo_root(&cwd)
                        .and_then(|root| dunce::canonicalize(root).ok())
                })
                .await
                .ok()??,
            )
        } else {
            None
        };
        let state = self.state.lock().await;
        if let Some(root) = command_root {
            let (_, identity) = state.repository.observed_workspace_identity.as_ref()?;
            if identity.repository_root.as_deref() != root.to_str() {
                return None;
            }
        }
        let (epoch, identity_hash) = state.repository.observed_workspace_identity_hash.as_ref()?;
        if *epoch != state.repository.epoch {
            return None;
        }
        Some(identity_hash.clone())
    }

    /// Enrich the existing identity even when an exit-only watcher got there
    /// first. A later failure must never be overwritten by a weaker success.
    pub(crate) async fn record_terminal_facts(
        &self,
        (process_id, parent, incarnation): (u32, &str, uuid::Uuid),
        (exit_code, failure_cause): (Option<i32>, Option<&str>),
        sandbox_denied: bool,
        search_no_match: bool,
        outcome: Option<&'static str>,
        (process_exited, output_drained): (bool, bool),
        exact_streams: Option<[String; 2]>,
    ) {
        let mut facts = CommandTerminalFacts {
            process_exited,
            output_drained,
            success: (process_exited && (sandbox_denied || exit_code.is_some() || failure_cause.is_some()))
                .then_some(!sandbox_denied && failure_cause.is_none()
                    && (exit_code == Some(0) || search_no_match || outcome == Some("differences_found"))),
            search_no_match,
            outcome,
            sandbox_denied,
            failure_cause: failure_cause.map(|cause| cause.chars().take(2048).collect()),
            sampling_signal: None,
        };
        let mut state = self.state.lock().await;
        let process = &mut state.process;
        let slot = if let Some(running) = process.running.get_mut(&process_id).filter(|command| {
            command.parent_tool_execution_id.0 == parent && command.incarnation == incarnation
        }) {
            Some((running.execution_id, &mut running.terminal_facts))
        } else if let Some(pending) = process
            .pending_by_execution_id
            .values_mut()
            .find(|pending| {
                pending.process_id == process_id
                    && pending.command.parent_tool_execution_id.0 == parent
                    && pending.command.incarnation == incarnation
            })
        {
            Some((pending.command.execution_id, &mut pending.command.terminal_facts))
        } else {
            process
                .completion_receipts
                .iter_mut()
                .find(|(_, receipt)| {
                    receipt.process_id == process_id
                        && receipt.parent_tool_execution_id.0 == parent
                        && receipt.incarnation == incarnation
                })
                .map(|(id, receipt)| (*id, &mut receipt.terminal_facts))
        };
        if let Some((execution_id, slot)) = slot {
            if let Some(previous) = slot.as_ref() {
                facts.process_exited |= previous.process_exited;
                facts.output_drained |= previous.output_drained;
                facts.sandbox_denied |= previous.sandbox_denied;
                facts.sampling_signal = previous.sampling_signal.clone();
                // Exit-only and duplicate observers must not erase a known
                // late failure merely because they have no diagnostic of their own.
                facts.failure_cause = facts
                    .failure_cause
                    .or_else(|| previous.failure_cause.clone());
                facts.success = if previous.success == Some(false) {
                    Some(false)
                } else {
                    facts.success.or(previous.success)
                };
                facts.search_no_match |= previous.search_no_match;
                facts.outcome = facts.outcome.or(previous.outcome);
            }
            if facts.sandbox_denied || facts.failure_cause.is_some() {
                facts.success = Some(false);
                facts.outcome = None;
            }
            facts.search_no_match &= facts.success == Some(true);
            *slot = Some(facts);
            if process_exited && output_drained && let Some(streams) = exact_streams {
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

    /// Candidate handles only, never evidence that results or consumed inputs
    /// are interchangeable. The process owner must still confirm live identity.
    pub(crate) async fn matching_running_commands(
        &self,
        key: &CommandAttemptKey,
    ) -> Vec<(u32, uuid::Uuid)> {
        let Some(environment) = key.execution_context.get("environment") else {
            return Vec::new();
        };
        let state = self.state.lock().await;
        state.process.running.iter().filter_map(|(id, running)| {
            let other = &running.key;
            (key.environment_id == other.environment_id
                && key.cwd == other.cwd
                && key.command == other.command
                && other.execution_context.get("environment") == Some(environment))
                .then_some((*id, running.incarnation))
        }).collect()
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
        let process_exited = exit_observed || facts.is_some_and(|facts| facts.process_exited);
        let (artifact_id, bytes, error) = artifact.model_projection();
        let mut result = serde_json::json!({
            "output_reference": RawOutputArtifact::output_reference(Some(artifact)),
            "polled_session_id": process_id, "incarnation": incarnation,
            "completion_provenance": {
                "source": "command_execution_ledger",
                "execution_id": execution_id.0,
                "parent_tool_execution_id": parent,
            },
            "execution_state": if process_exited { "exited" } else { "unknown" },
            "process_exited": process_exited,
            "output_drained": facts.map(|facts| facts.output_drained),
            "exit_code": exit_code,
            "output": "", "output_complete": false, "output_reduced": true,
            "raw_output_artifact_retention_limit_hit": artifact.retention_limit_hit(),
            "completion_recovered": true,
            "success": facts.and_then(|facts| facts.success),
            "search_no_match": facts.is_some_and(|facts| facts.search_no_match),
            "outcome": facts.and_then(|facts| facts.outcome),
            "error": facts.and_then(|facts| facts.failure_cause.as_deref()).or_else(|| {
                facts.is_none().then_some("Terminal outcome details were not retained; do not infer successful execution from the exit code or replay the command.")
            }),
            "terminal_facts_available": facts.is_some(),
            "retained_artifact_complete": RawOutputArtifact::output_reference(Some(artifact))["capture_complete"],
            "notice": "Retained process receipt, not a live control handle. Retirement alone does not establish exit or complete output capture. Output is not replayed; use the retained output reference. Do not restart the command.",
        });
        if facts.is_some_and(|facts| facts.sandbox_denied) {
            result["tool_failure"] = serde_json::json!(crate::tools::context::executor_sandbox_denial_failure());
        }
        if let Some(signal) = facts.and_then(|facts| facts.sampling_signal.as_ref()) {
            result["_sampling_request_signal"] = signal.clone();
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
            result["recovery_selector"] =
                serde_json::json!({"kind":"bytes", "start":0, "end":bytes.min(4096)});
            result["recovery"] = serde_json::json!({"tool":"read_tool_output", "arguments": {
                "artifact_id":id.to_string(), "selectors":[{"kind":"bytes", "start":0, "end":bytes.min(4096)}]
            }});
        }
        let streams = if recover_streams && process_exited
            && facts.is_some_and(|facts| facts.output_drained)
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
        let process = &mut state.process;
        let slot = if let Some(command) = process.running.get_mut(&process_id)
            .filter(|command| command.incarnation == incarnation && command.parent_tool_execution_id.0 == parent) {
            command.terminal_facts.as_mut()
        } else if let Some(pending) = process.pending_by_execution_id.values_mut().find(|pending|
            pending.process_id == process_id && pending.command.incarnation == incarnation
                && pending.command.parent_tool_execution_id.0 == parent) {
            pending.command.terminal_facts.as_mut()
        } else {
            process.completion_receipts.values_mut().find(|receipt|
                receipt.process_id == process_id && receipt.incarnation == incarnation
                    && receipt.parent_tool_execution_id.0 == parent)
                .and_then(|receipt| receipt.terminal_facts.as_mut())
        };
        if let Some(facts) = slot { facts.sampling_signal = Some(signal); }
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

    pub(crate) async fn finish_turn_before_terminal(&self, turn_id: &str) {
        let mut state = self.state.lock().await;
        state
            .repository
            .observed_turn_mutation_revisions
            .remove(turn_id);
    }

    pub(crate) async fn update_running_artifact(
        &self,
        process_id: u32,
        incarnation: uuid::Uuid,
        artifact: RawOutputArtifact,
    ) {
        let mut state = self.state.lock().await;
        debug_assert_command_execution_invariants(&state);
        let process = &mut state.process;
        if let Some(running) = process.running.get_mut(&process_id)
            .filter(|running| running.incarnation == incarnation)
        {
            running.artifact = artifact;
        } else if let Some(pending) = process.pending_by_execution_id.values_mut()
            .find(|pending| pending.process_id == process_id && pending.command.incarnation == incarnation)
        {
            pending.command.artifact = artifact;
        } else if let Some(receipt) = process.completion_receipts.values_mut()
            .find(|receipt| receipt.process_id == process_id && receipt.incarnation == incarnation)
        {
            receipt.artifact = artifact;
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
