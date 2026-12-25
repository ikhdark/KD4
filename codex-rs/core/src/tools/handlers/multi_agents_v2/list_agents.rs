//! Lists agents with their durable tasks.

mod report_recovery;

use super::*;
use crate::agent::control::agent_matches_prefix;
use crate::agent::control::ListedAgent;
use codex_tools::builtin_specs::CompletedAgentStatus;
use codex_tools::builtin_specs::create_list_agents_tool;
use codex_tools::ToolSpec;
use serde_json::json;
use std::sync::Arc;
use report_recovery::retain_agent_reports;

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
        target::register_session_root(&session, &turn);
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
        let (agents, mut task_snapshots) = session
            .services
            .agent_control
            .list_agents_with_task_snapshots(resolved_prefix.as_ref())
            .await
            .map_err(collab_spawn_error)?;
        let coordinator = session.services.agent_control.task_coordinator();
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
                    .is_some_and(|prefix| !agent_matches_prefix(Some(&binding.agent_path), prefix))
                {
                    continue;
                }
                let snapshot = task_snapshots.remove(&binding.assignment_id)
                    .filter(|task| task.current_attempt.attempt_id == binding.attempt_id);
                let loaded = match snapshot {
                    Some(task) => Ok(task),
                    None => coordinator.get_agent_task(binding.assignment_id, Some(0)).await,
                };
                let mut row = json!({
                    "assignment_id": binding.assignment_id, "attempt_id": binding.attempt_id,
                    "agent_path": binding.agent_path, "task_name": binding.task_name,
                });
                let task = match loaded {
                    Ok(task) if task.current_attempt.attempt_id == binding.attempt_id => task,
                    Ok(_) => {
                        row["health"] = json!(TaskHealth::BindingChanged);
                        row["obligation_resolved"] = false.into();
                        typed_tasks.push(row);
                        continue;
                    }
                    Err(error) if assignment_local_failure(&error) => {
                        row["health"] = json!(TaskHealth::Unavailable);
                        row["obligation_resolved"] = false.into();
                        row["error"] = task_store_error_detail("list_agents", error).into();
                        typed_tasks.push(row);
                        continue;
                    }
                    Err(error) => return Err(FunctionCallError::RespondToModel(task_store_error_detail("list_agents", error))),
                };
                let status = &task.workspace_status;
                row["workspace_id"] = json!(task.assignment.workspace_id);
                row["last_progress_at"] = json!(status.last_progress_at);
                row["lease_state"] = json!(status.lease_state);
                row["pending_gates"] = json!(status.pending_gates);
                row["stale_reason"] = json!(status.stale_reason);
                row["next_required_action"] = json!(status.next_required_action);
                row["nudge_sent_at"] = json!(status.nudge_sent_at);
                typed_tasks.push(row);
            }
        }

        let report_retrieval = session.child_report_retrieval().await.into_iter().filter(|report| {
                resolved_prefix.as_ref().is_none_or(|prefix| {
                    report["agent_path"].as_str().is_some_and(|path| agent_matches_prefix(Some(path), prefix))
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

#[derive(Debug, Serialize)]
pub(crate) struct ListAgentsResult {
    agents: Vec<ListedAgentView>,
    typed_tasks: Vec<JsonValue>,
    unresolved_descendants: Vec<(codex_protocol::ThreadId, String)>,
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
            self.task_text_recovery = Some(format!("Call the advertised agent_team/list entrypoint with compact:false, status_only:false, and no since_revision to retrieve current task messages and reports that fit inline. Use completed_report_recovery for the exact omitted report snapshot. A changed/unknown revision returns a replacement snapshot for the requested view; unchanged:true preserves the prior visible snapshot, including its failures. Hidden report recovery can change independently.{failure}"));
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

}

impl ToolOutput for ListAgentsResult {
    json_output_methods!("list_agents", Some(true));

    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        let mut metadata = crate::tools::handlers::multi_agents_v2::json_output::tool_output_projection_metadata(self, true)?;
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
}
