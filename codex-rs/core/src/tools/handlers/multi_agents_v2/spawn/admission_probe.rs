//! Owns refusing a correctable assignment before anything is reserved.

use std::collections::HashSet;
use std::sync::Arc;

use codex_agent_task_store::AssignmentKind;
use codex_agent_task_store::StoreError;
use codex_agent_task_store::repository_lineage_id;
use codex_git_utils::get_git_repo_root;
use codex_utils_absolute_path::AbsolutePathBuf;
use tokio_util::sync::CancellationToken;

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::ToolInvocation;
use crate::tools::flat_tool_name;
use crate::tools::handlers::argument_refusal;

use super::admission_metrics::emit_admission_rejection_metric;
use super::arguments::AssignmentRequest;
use super::arguments::TypedAssignmentArgs;
use super::launch::await_spawn_read_only;
use super::refusals::spawn_error_text;
use super::refusals::typed_task_store_error;

/// Durable admission normalizes the assignment again, but only after capacity
/// reservation and task-store work. Run the same read-only normalization
/// against the same repository root first so a correctable contract or scope
/// refusal can report that nothing started. The durable root session id is
/// known only after store startup; normalization checks only that it is
/// non-empty, so this probe uses the caller's session id. Other outcomes,
/// including an unresolvable repository identity, keep the staged path.
pub(super) async fn refuse_correctable_assignment(
    session: &Arc<Session>,
    turn: &TurnContext,
    assignment: &TypedAssignmentArgs,
    assignment_kind: AssignmentKind,
    admission_cwd: &AbsolutePathBuf,
    cancellation_token: &CancellationToken,
) -> Result<(), FunctionCallError> {
    let cwd = admission_cwd.to_path_buf();
    let draft = assignment
        .clone()
        .into_draft(session.thread_id.to_string(), assignment_kind);
    let stop = cancellation_token.clone();
    let refusal = await_spawn_read_only(session, cancellation_token, move || {
        let repo_root = get_git_repo_root(&cwd).unwrap_or(cwd);
        if stop.is_cancelled()
            || repository_lineage_id(&repo_root).is_err()
            || stop.is_cancelled()
        {
            return None;
        }
        match draft.normalize(&repo_root) {
            Err(error @ (StoreError::InvalidAssignment(_) | StoreError::InvalidScope(_))) => {
                Some(error)
            }
            _ => None,
        }
    })
    .await?
    .unwrap_or(None);
    if let Some(error) = refusal {
        // Keep the admission rejection count the staged path recorded for
        // this refusal; no reservation was attempted, so no lifecycle count.
        emit_admission_rejection_metric(&turn.session_telemetry);
        let kind = if matches!(error, StoreError::InvalidScope(_)) {
            "spawn_agent_scope"
        } else {
            "spawn_agent_assignment"
        };
        return Err(argument_refusal(spawn_error_text(error), kind));
    }
    Ok(())
}

fn root_only_tool(tool: &str) -> String {
    format!("Workers cannot use external tools, and this assignment names {tool}. Use it yourself and give the worker what it returns, or leave it out. Nothing was started.")
}

/// An external tool that the assignment names in full. The worker would find out only when it
/// gets there.
pub(super) async fn refuse_external_tools(
    invocation: &ToolInvocation,
    assignment: &AssignmentRequest,
) -> Result<(), FunctionCallError> {
    let text = assignment.objective.iter().map(String::as_str)
        .chain(assignment.acceptance_criteria.iter().flatten().map(super::super::criteria::CriterionArgs::text))
        .collect::<Vec<_>>().join("\n");
    if !text.contains("__") {
        return Ok(());
    }
    let words = text.split(|letter: char| !(letter.is_ascii_alphanumeric() || matches!(letter, '_' | '-')))
        .collect::<HashSet<_>>();
    let snapshot = invocation.step_context.mcp_tool_snapshot().await;
    let named = snapshot.tools.iter().map(|tool| flat_tool_name(&tool.canonical_tool_name()).into_owned())
        .find(|name| name.contains("__") && words.contains(name.as_str()));
    match named {
        Some(tool) => Err(argument_refusal(root_only_tool(&tool), "spawn_agent_assignment")),
        None => Ok(()),
    }
}

/// The store's own rules about the workers that an assignment names, asked before the one that
/// is taken over is stopped. Admission applies them again.
pub(super) async fn refuse_inadmissible_references(
    session: &Arc<Session>,
    assignment: &TypedAssignmentArgs,
    assignment_kind: AssignmentKind,
    admission_cwd: &AbsolutePathBuf,
    cancellation_token: &CancellationToken,
) -> Result<(), FunctionCallError> {
    let coordinator = session.services.agent_control.task_coordinator();
    let (Some(store), Some(root)) = (coordinator.store(), coordinator.root_session_id()) else {
        return Ok(()); // Admission reports it.
    };
    let cwd = admission_cwd.to_path_buf();
    let repo_root = await_spawn_read_only(session, cancellation_token, move || get_git_repo_root(&cwd).unwrap_or(cwd))
        .await?
        .map_err(|error| FunctionCallError::RespondToModel(spawn_error_text(error)))?;
    store.refuse_inadmissible_references(&repo_root, assignment.clone().into_draft(root, assignment_kind)).await
        .map_err(typed_task_store_error)
}
