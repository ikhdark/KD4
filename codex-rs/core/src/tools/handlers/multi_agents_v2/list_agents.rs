use super::*;
use crate::agent::control::{AgentReportIdentity, AgentReportSnapshot, ListedAgent};
use crate::tools::handlers::multi_agents_spec::create_list_agents_tool;
use codex_tools::ToolSpec;
use serde_json::json;
use std::sync::Arc;

// Bound repeated report bodies while keeping membership and structural status inline.
const INLINE_AGENT_REPORT_BUDGET_BYTES: usize = 32 * 1024;

struct ReportBudget(usize);

impl std::io::Write for ReportBudget {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.checked_sub(bytes.len()).ok_or_else(|| {
            std::io::Error::other("inline agent report budget exceeded")
        })?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) struct Handler;

impl ToolExecutor<ToolInvocation> for Handler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("list_agents")
    }

    fn spec(&self) -> ToolSpec {
        create_list_agents_tool()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        // A read-only agent/task snapshot must not take the global exclusive
        // workspace gate: that serializes independent siblings and stalls the
        // shared polls write_stdin issues in the same batch. Mirrors wait.rs.
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl Handler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            session,
            step_context,
            payload,
            call_id,
            ..
        } = invocation;
        let turn = Arc::clone(&step_context.turn);
        let arguments = function_arguments(payload)?;
        let mut args: ListAgentsArgs = parse_arguments(&arguments)?;
        // Normalize once so live agents and durable tasks use the same filter.
        args.path_prefix = args
            .path_prefix
            .map(|prefix| prefix.trim_end_matches('/').to_string());
        session
            .services
            .agent_control
            .register_session_root(session.thread_id, turn.parent_thread_id);
        let (agents, mut task_snapshots) = session
            .services
            .agent_control
            .list_agents_with_task_snapshots(&turn.session_source, args.path_prefix.as_deref())
            .await
            .map_err(collab_spawn_error)?;
        let coordinator = session.services.agent_control.task_coordinator();
        if coordinator.store().is_none() {
            coordinator
                .initialize_for_workspace_coordination(
                    session.services.state_db.clone(),
                    turn.config.sqlite_home.clone(),
                    turn.config.model_provider_id.clone(),
                    session.services.agent_control.session_id().to_string(),
                    turn.config.ephemeral,
                )
                .await
                .map_err(|error| {
                    task_store_context_error(
                        "list_agents",
                        "list_agents: durable typed-task state could not initialize",
                        error,
                    )
                })?;
        }
        let resolved_prefix = args
            .path_prefix
            .as_deref()
            .map(|prefix| {
                turn.session_source
                    .get_agent_path()
                    .unwrap_or_else(AgentPath::root)
                    .resolve(prefix)
                    .map_err(FunctionCallError::RespondToModel)
            })
            .transpose()?;
        let mut typed_tasks = Vec::new();
        if let (Some(store), Some(root_session_id)) =
            (coordinator.store(), coordinator.root_session_id())
        {
            let bindings = store
                .list_agent_task_bindings(root_session_id, None)
                .await
                .map_err(|error| {
                    task_store_context_error(
                        "list_agents",
                        "list_agents: durable typed-task state is unavailable",
                        error,
                    )
                })?;
            for binding in bindings {
                if resolved_prefix
                    .as_ref()
                    .is_some_and(|prefix| !agent_path_matches_prefix(&binding.agent_path, prefix))
                {
                    continue;
                }
                let snapshot = task_snapshots.remove(&binding.assignment_id)
                    .filter(|task| task.current_attempt.attempt_id == binding.attempt_id);
                let loaded = match snapshot {
                    Some(task) => Ok(task),
                    None => coordinator.get_agent_task(binding.assignment_id, Some(0)).await,
                };
                let task = match loaded {
                    Ok(task) if task.current_attempt.attempt_id == binding.attempt_id => task,
                    Ok(_) => {
                        typed_tasks.push(json!({
                            "assignment_id": binding.assignment_id, "attempt_id": binding.attempt_id,
                            "agent_path": binding.agent_path, "task_name": binding.task_name,
                            "health": "binding_changed", "obligation_resolved": false,
                        }));
                        continue;
                    }
                    Err(error) if assignment_local_failure(&error) => {
                        typed_tasks.push(json!({
                            "assignment_id": binding.assignment_id, "attempt_id": binding.attempt_id,
                            "agent_path": binding.agent_path, "task_name": binding.task_name,
                            "health": "unavailable", "obligation_resolved": false,
                            "error": task_store_error_detail("list_agents", error),
                        }));
                        continue;
                    }
                    Err(error) => return Err(FunctionCallError::RespondToModel(task_store_error_detail("list_agents", error))),
                };
                typed_tasks.push(json!({
                    "assignment_id": binding.assignment_id,
                    "attempt_id": binding.attempt_id,
                    "agent_path": binding.agent_path,
                    "task_name": binding.task_name,
                    "workspace_id": task.assignment.workspace_id,
                    "epoch": task.workspace_status.epoch,
                    "last_progress_at": task.workspace_status.last_progress_at,
                    "lease_state": task.workspace_status.lease_state,
                    "pending_gates": task.workspace_status.pending_gates,
                    "stale_reason": task.workspace_status.stale_reason,
                    "next_required_action": task.workspace_status.next_required_action,
                    "nudge_sent_at": task.workspace_status.nudge_sent_at,
                }));
            }
        }

        let report_retrieval = session.child_report_retrieval().await.into_iter().filter(|report| {
                resolved_prefix.as_ref().is_none_or(|prefix| {
                    report["agent_path"].as_str().is_some_and(|path| agent_path_matches_prefix(path, prefix))
                })
            }).collect();
        let mut result = ListAgentsResult {
            agents: agents.into_iter().map(ListedAgentView::from).collect(),
            typed_tasks,
            unresolved_descendants: coordinator.unavailable_descendants(),
            revision: String::new(),
            unchanged: false,
            task_text_recovery: None,
            completed_report_recovery: None,
            report_retrieval,
        };
        let over_report_budget = result.reports_exceed_inline_budget(args.status_only);
        if args.status_only || over_report_budget {
            let reports = result.report_sources(over_report_budget);
            if !reports.is_empty() {
                match retain_agent_reports(&session, call_id, &reports).await {
                    Ok(recovery) => {
                        result.omit_reports(over_report_budget);
                        result.completed_report_recovery = Some(recovery);
                    }
                    Err(error) => {
                        // An unprotected or incomplete recovery must not hide
                        // the producer's only complete report.
                        result.task_text_recovery.get_or_insert_with(String::new)
                            .push_str(&format!(" Report retention failed; full reports remain inline: {error}"));
                    }
                }
            }
        }
        result.apply_view(&args, &session.thread_id.to_string())?;
        Ok(boxed_tool_output(result))
    }
}

impl CoreToolRuntime for Handler {
    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListAgentsArgs {
    path_prefix: Option<String>,
    #[serde(default)]
    compact: bool,
    #[serde(default)]
    status_only: bool,
    since_revision: Option<String>,
}

#[derive(Debug, Serialize)]
struct ListedAgentView {
    agent_name: String,
    agent_status: ListedAgentStatus,
    #[serde(skip)]
    cold_report_revision: Option<crate::agent::status::ColdAgentReportRevision>,
    last_task_message: Option<String>,
    runtime_loaded: bool,
}

impl From<ListedAgent> for ListedAgentView {
    fn from(agent: ListedAgent) -> Self {
        Self {
            agent_name: agent.agent_name,
            agent_status: ListedAgentStatus::Full(agent.agent_status),
            cold_report_revision: agent.cold_report_revision,
            last_task_message: agent.last_task_message,
            runtime_loaded: agent.runtime_loaded,
        }
    }
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(untagged)]
enum ListedAgentStatus {
    Full(Arc<AgentStatus>),
    StatusOnly(CompletedAgentStatus),
}

impl ListedAgentStatus {
    fn full(&self) -> Option<&Arc<AgentStatus>> {
        match self {
            Self::Full(status) => Some(status),
            Self::StatusOnly(_) => None,
        }
    }

    fn has_completed_report(&self) -> bool {
        matches!(self.full().map(Arc::as_ref), Some(AgentStatus::Completed(_) | AgentStatus::CompletedWithSurface { .. }))
    }

    fn has_failure_report(&self) -> bool {
        matches!(self.full().map(Arc::as_ref), Some(AgentStatus::Errored(_) | AgentStatus::Stopped { .. }))
    }
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CompletedAgentStatus {
    Completed,
    CompletedWithSurface,
}

#[derive(Debug, Serialize)]
pub(crate) struct ListAgentsResult {
    agents: Vec<ListedAgentView>,
    typed_tasks: Vec<JsonValue>,
    unresolved_descendants: Vec<(String, String)>,
    revision: String,
    unchanged: bool,
    task_text_recovery: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    completed_report_recovery: Option<JsonValue>,
    report_retrieval: Vec<JsonValue>,
}

impl ListAgentsResult {
    fn apply_view(&mut self, args: &ListAgentsArgs, root: &str) -> Result<(), FunctionCallError> {
        use sha2::Digest;
        if args.compact || args.status_only {
            for agent in &mut self.agents {
                agent.last_task_message = None;
            }
            let failure = self.task_text_recovery.take().unwrap_or_default();
            self.task_text_recovery = Some(format!("Call the advertised list_agents entrypoint with compact:false, status_only:false, and no since_revision to retrieve current task messages and reports that fit inline. Use completed_report_recovery for the exact omitted report snapshot. A changed/unknown revision returns a replacement snapshot for the requested view; unchanged:true preserves the prior visible snapshot, including its failures. Hidden report recovery can change independently.{failure}"));
        }
        // Hash only the delivered view. Omitted report bytes have their own
        // canonical recovery identity, which is returned even on unchanged
        // views. Retention failures leave full reports inline and therefore
        // still invalidate this fingerprint. This is never a freshness witness.
        let bytes = serde_json::to_vec(&json!([
            root, args.path_prefix, args.compact, args.status_only, self.agents, self.typed_tasks,
            self.unresolved_descendants, self.task_text_recovery, self.report_retrieval,
        ]))
        .map_err(|error| FunctionCallError::RespondToModel(format!("list_agents: snapshot serialization failed: {error}")))?;
        self.revision = hex::encode(sha2::Sha256::digest(bytes));
        if args.since_revision.as_ref() == Some(&self.revision) {
            self.unchanged = true;
            self.agents.clear();
            self.typed_tasks.clear();
            self.unresolved_descendants.clear();
            self.report_retrieval.clear();
        }
        Ok(())
    }

    fn reports_exceed_inline_budget(&self, omit_completed: bool) -> bool {
        let mut budget = ReportBudget(INLINE_AGENT_REPORT_BUDGET_BYTES);
        self.agents.iter().any(|agent| {
            let status = &agent.agent_status;
            (status.has_failure_report() || (!omit_completed && status.has_completed_report()))
                && serde_json::to_writer(&mut budget, status).is_err()
        })
    }

    fn report_sources(&self, include_failures: bool) -> Vec<ReportSource<'_>> {
        self.agents.iter().filter_map(|agent| {
            let status = &agent.agent_status;
            if status.has_completed_report() || (include_failures && status.has_failure_report()) {
                return Some(ReportSource {
                    name: agent.agent_name.as_str(),
                    status: status.full()?,
                    cold_revision: agent.cold_report_revision.as_ref(),
                });
            }
            None
        }).collect()
    }

    fn omit_reports(&mut self, include_failures: bool) {
        for agent in &mut self.agents {
            // Keep the exact failure/stop classification; only the report text
            // moves to immutable recovery. Never invent a surfaced value.
            agent.agent_status = match agent.agent_status.full().map(Arc::as_ref) {
                Some(AgentStatus::Completed(_)) => ListedAgentStatus::StatusOnly(CompletedAgentStatus::Completed),
                Some(AgentStatus::CompletedWithSurface { .. }) => ListedAgentStatus::StatusOnly(CompletedAgentStatus::CompletedWithSurface),
                Some(AgentStatus::Errored(_)) if include_failures => {
                    ListedAgentStatus::Full(Arc::new(AgentStatus::Errored("Full error in completed_report_recovery".into())))
                }
                Some(AgentStatus::Stopped { stop_cause, .. }) if include_failures => {
                    ListedAgentStatus::Full(Arc::new(AgentStatus::Stopped {
                        last_agent_message: None,
                        stop_cause: stop_cause.clone(),
                    }))
                }
                _ => continue,
            };
        }
    }
}

struct ReportSource<'a> {
    name: &'a str,
    status: &'a Arc<AgentStatus>,
    cold_revision: Option<&'a crate::agent::status::ColdAgentReportRevision>,
}

async fn retain_agent_reports(
    session: &Arc<crate::session::Session>,
    call_id: String,
    reports: &[ReportSource<'_>],
) -> Result<JsonValue, String> {
    let cached = session.agent_report_snapshot.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    if let Some(cached) = cached
        && cached.reports.len() == reports.len()
        && cached.reports.iter().zip(reports).all(|((path, previous), report)| {
            path == report.name && previous.matches(report.status, report.cold_revision)
        })
        && let Some(artifact_id) = session.reusable_protected_tool_artifact(
            &cached.call_id, cached.bytes, &cached.sha256,
        ).await
    {
        return Ok(agent_report_recovery(&artifact_id, cached.bytes, &cached.sha256));
    }

    // The visible polling revision does not include hidden report contents.
    // Retention is keyed to the owner status or durable receipt identity.
    let snapshot = json!({"agents": reports.iter().map(|report| json!({
        "agent_name": report.name,
        "agent_status": report.status.as_ref(),
    })).collect::<Vec<_>>()});
    let canonical = Arc::new(codex_tools::CanonicalToolResult::json(snapshot));
    let artifact = session.create_source_snapshot_artifact(call_id.clone(), Arc::clone(&canonical), None).await;
    let artifact_id = artifact.artifact_id().filter(|_| {
        artifact.complete && artifact.retained_bytes == canonical.exact_bytes && artifact.unavailable_ranges.is_empty()
    }).ok_or_else(|| artifact.error.unwrap_or_else(|| "incomplete snapshot".into()))?;
    *session.agent_report_snapshot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some(Arc::new(AgentReportSnapshot {
            reports: reports.iter().map(|report| {
                let identity = match report.cold_revision {
                    Some(revision) => AgentReportIdentity::Cold(revision.clone()),
                    None => AgentReportIdentity::Loaded(Arc::downgrade(report.status)),
                };
                (report.name.to_string(), identity)
            }).collect(),
            call_id,
            bytes: canonical.exact_bytes,
            sha256: canonical.sha256.clone(),
        }));
    Ok(agent_report_recovery(&artifact_id, canonical.exact_bytes, &canonical.sha256))
}

fn agent_report_recovery(artifact_id: &str, bytes: u64, sha256: &str) -> JsonValue {
    json!({
        "tool": "read_tool_output",
        "arguments": {
            "artifact_id": artifact_id,
            "selectors": [{"kind": "json_pointer", "pointer": "/agents"}],
        },
        "canonical_sha256": sha256,
        "canonical_bytes": bytes,
    })
}

fn agent_path_matches_prefix(agent_path: &str, prefix: &AgentPath) -> bool {
    prefix.is_root()
        || agent_path == prefix.as_str()
        || agent_path.starts_with(&format!("{}/", prefix.as_str()))
}

impl ToolOutput for ListAgentsResult {
    fn log_preview(&self) -> String {
        tool_output_json_text(self, "list_agents")
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        let mut metadata = crate::tools::handlers::multi_agents_common::tool_output_projection_metadata(self, true)?;
        metadata.essential_inline["revision"] = json!(self.revision);
        metadata.essential_inline["unchanged"] = json!(self.unchanged);
        if let Some(recovery) = &self.task_text_recovery {
            metadata.essential_inline["task_text_recovery"] = json!(recovery);
        }
        if let Some(recovery) = &self.completed_report_recovery {
            metadata.essential_inline["completed_report_recovery"] = recovery.clone();
        }
        Some(metadata)
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        tool_output_response_item(call_id, payload, self, Some(true), "list_agents")
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        tool_output_code_mode_result(self, "list_agents")
    }
}
