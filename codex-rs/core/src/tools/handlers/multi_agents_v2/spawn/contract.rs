//! Completes what the caller wrote into the contract that is admitted. A worker that takes over
//! or reviews another one inherits everything that the caller left out.

use std::path::Path;
use std::sync::Arc;

use codex_agent_task_store::AcceptanceCriterion;
use codex_agent_task_store::AgentTask;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AssignmentRelation;
use codex_agent_task_store::AttemptRef;
use codex_agent_task_store::AttemptState;
use codex_agent_task_store::CriterionEvidencePolicy;
use codex_agent_task_store::DeclaredScope;
use codex_agent_task_store::RepoScope;
use codex_agent_task_store::WriteProhibition;
use codex_agent_task_store::repository_workspace_id;
use codex_git_utils::get_git_repo_root;
use codex_utils_absolute_path::AbsolutePathBuf;

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::tools::handlers::argument_refusal;
use crate::tools::handlers::read_file::MAX_FILE_BYTES;

use super::arguments::AssignmentRequest;
use super::arguments::SpawnAgentArgs;
use super::arguments::SpawnRequest;
use super::arguments::TypedAssignmentArgs;
use super::handoff::RelatedWork;
use super::prerequisites::ResolvedReferences;
use super::refusals::typed_task_store_error;

const CONTRACT_REFUSAL: &str = "spawn_agent_assignment";
const COMPLETED_NEEDS_NEW_OUTCOME: &str =
    "That worker completed its assignment, so nothing is left to take over. State the new outcome in objective, or use reviews to have the result checked.";
const ABANDONED_HAS_NO_RESULT: &str =
    "That worker was abandoned and left no result to review. Use takes_over to have its work continued.";
/// A longer list is read through the folders of the write scope instead.
const MAX_REVIEWED_FILES: usize = 40;

fn cannot_take_over_review(reviewed: &str) -> String {
    format!("That worker was a reviewer, and its verdicts are its own. Spawn a new review instead, with reviews: {reviewed}.")
}

pub(super) struct CompletedSpawn {
    pub(super) args: SpawnAgentArgs,
    pub(super) related: Option<RelatedWork>,
}

pub(super) async fn complete(
    session: &Arc<Session>,
    request: SpawnRequest,
    references: ResolvedReferences,
    parent_cwd: &AbsolutePathBuf,
) -> Result<CompletedSpawn, FunctionCallError> {
    let SpawnRequest { assignment, task_name, mut cwd, rival: _ } = request;
    let target = references.takes_over.or(references.reviews);
    let Some(target) = target else {
        let assignment = plain(assignment, references)?;
        return Ok(CompletedSpawn { args: SpawnAgentArgs { assignment, task_name, cwd }, related: None });
    };
    let coordinator = session.services.agent_control.task_coordinator();
    let task = coordinator.get_agent_task(target, Some(0)).await.map_err(typed_task_store_error)?;
    let attempt = AttemptRef { assignment_id: target, attempt_id: task.current_attempt.attempt_id };
    let relation = if references.takes_over.is_some() {
        AssignmentRelation::TakesOver(attempt)
    } else {
        AssignmentRelation::Reviews(attempt)
    };
    if cwd.is_none() {
        cwd = other_checkout(session, &task, parent_cwd).await?;
    }
    let assignment = match relation {
        AssignmentRelation::TakesOver(_) => {
            if let Some(AssignmentRelation::Reviews(reviewed)) = task.assignment.relation {
                return Err(argument_refusal(cannot_take_over_review(&agent_name(session, reviewed.assignment_id)), CONTRACT_REFUSAL));
            }
            taken_over(assignment, references, relation, &task)?
        }
        AssignmentRelation::Reviews(_) => review(session, assignment, references, relation, &task).await?,
    };
    let related = RelatedWork::new(relation, coordinator.binding_for_assignment(target), &task);
    Ok(CompletedSpawn { args: SpawnAgentArgs { assignment, task_name, cwd }, related: Some(related) })
}

fn plain(
    request: AssignmentRequest,
    references: ResolvedReferences,
) -> Result<TypedAssignmentArgs, FunctionCallError> {
    let own = request.own_contract()?;
    Ok(TypedAssignmentArgs {
        objective: own.objective,
        acceptance_criteria: own.acceptance_criteria.into_iter().map(Into::into).collect(),
        read_scope: read_scope_or_all(request.read_scope, &own.write_scope),
        write_scope: own.write_scope,
        stop_condition: request.stop_condition.unwrap_or_default(),
        dependencies: references.dependencies,
        prohibited_changes: request.prohibited_changes.unwrap_or_default(),
        relation: None,
    })
}

/// Without named inputs a reader may look at the whole repository.
fn read_scope_or_all(read: Option<Vec<DeclaredScope>>, write: &[DeclaredScope]) -> Vec<DeclaredScope> {
    let read = read.unwrap_or_default();
    if read.is_empty() && write.is_empty() {
        return vec![RepoScope { path: ".".into(), recursive: true }.into()];
    }
    read
}

fn inherited_scopes(scopes: &[RepoScope]) -> Vec<DeclaredScope> {
    scopes.iter().cloned().map(Into::into).collect()
}

/// A field the caller supplies replaces the inherited one, so that it can also be narrowed.
fn taken_over(
    request: AssignmentRequest,
    references: ResolvedReferences,
    relation: AssignmentRelation,
    task: &AgentTask,
) -> Result<TypedAssignmentArgs, FunctionCallError> {
    if task.current_attempt.state == AttemptState::Completed && request.objective.is_none() {
        return Err(argument_refusal(COMPLETED_NEEDS_NEW_OUTCOME, CONTRACT_REFUSAL));
    }
    let original = &task.assignment;
    let contract = original.effective_contract(task.current_attempt.amendment.as_ref());
    Ok(TypedAssignmentArgs {
        objective: request.objective.unwrap_or(contract.objective),
        acceptance_criteria: request.acceptance_criteria.map_or(contract.acceptance_criteria, |criteria| {
            criteria.into_iter().map(Into::into).collect()
        }),
        read_scope: request.read_scope.unwrap_or_else(|| inherited_scopes(&original.read_scope)),
        write_scope: request.write_scope.unwrap_or_else(|| inherited_scopes(&original.write_scope)),
        stop_condition: request.stop_condition.unwrap_or(contract.stop_condition),
        dependencies: references.dependencies,
        prohibited_changes: request.prohibited_changes.unwrap_or_else(|| {
            original.prohibited_changes.iter()
                .map(|WriteProhibition::Paths { scopes }| WriteProhibition::Paths { scopes: inherited_scopes(scopes) })
                .collect()
        }),
        relation: Some(relation),
    })
}

fn review_objective(agent: &str, objective: &str, focus: Option<&str>) -> String {
    let mut text = format!(
        "Independently review whether the work of {agent} meets each acceptance criterion below.\n\nThe objective it was given:\n{objective}"
    );
    if let Some(focus) = focus {
        text.push_str(&format!("\n\nWhat this review should look at in particular:\n{focus}"));
    }
    text
}

/// The reviewer judges the same criteria. Criteria from the caller are additional questions.
async fn review(
    session: &Session,
    request: AssignmentRequest,
    references: ResolvedReferences,
    relation: AssignmentRelation,
    task: &AgentTask,
) -> Result<TypedAssignmentArgs, FunctionCallError> {
    if task.current_attempt.state == AttemptState::Abandoned {
        return Err(argument_refusal(ABANDONED_HAS_NO_RESULT, CONTRACT_REFUSAL));
    }
    let original = &task.assignment;
    let contract = original.effective_contract(task.current_attempt.amendment.as_ref());
    let agent = agent_name(session, original.assignment_id);
    // A verdict rests on what the reviewer cites. A policy that only a pass can satisfy would
    // leave no way to report a defect.
    let judged = contract.acceptance_criteria.into_iter()
        .chain(request.acceptance_criteria.unwrap_or_default().into_iter().map(Into::into))
        .map(|criterion| AcceptanceCriterion { evidence_policy: CriterionEvidencePolicy::default(), ..criterion });
    let read_scope = match request.read_scope {
        Some(scopes) => scopes,
        None => reviewed_scopes(session, task).await?,
    };
    Ok(TypedAssignmentArgs {
        objective: review_objective(&agent, &contract.objective, request.objective.as_deref()),
        acceptance_criteria: judged.collect(),
        read_scope,
        write_scope: request.write_scope.unwrap_or_default(),
        stop_condition: request.stop_condition.unwrap_or_default(),
        dependencies: references.dependencies,
        prohibited_changes: request.prohibited_changes.unwrap_or_default(),
        relation: Some(relation),
    })
}

fn agent_name(session: &Session, assignment_id: AssignmentId) -> String {
    session.services.agent_control.task_coordinator().binding_for_assignment(assignment_id)
        .map_or_else(|| assignment_id.to_string(), |binding| binding.agent_path)
}

/// The receipt of a reviewer has to rest on reading each named file as text. Any other changed
/// file is named through its folder.
async fn reviewed_scope(checkout: &Path, path: String) -> Option<RepoScope> {
    let file = checkout.join(&path);
    let metadata = tokio::fs::metadata(&file).await.ok().filter(std::fs::Metadata::is_file)?;
    let is_text = metadata.len() <= MAX_FILE_BYTES as u64
        && tokio::fs::read(&file).await.is_ok_and(|bytes| std::str::from_utf8(&bytes).is_ok_and(|text| !text.contains('\0')));
    if is_text {
        return Some(RepoScope { path, recursive: false });
    }
    let folder = path.rsplit_once('/').map_or(".", |(folder, _)| folder).to_string();
    Some(RepoScope { path: folder, recursive: true })
}

/// The changed files that still exist. Without any, what the worker was to read or change.
async fn reviewed_scopes(session: &Session, task: &AgentTask) -> Result<Vec<DeclaredScope>, FunctionCallError> {
    let changed = task.receipt.iter().flat_map(|receipt| &receipt.declared_changes)
        .map(|change| change.path.replace('\\', "/"))
        .collect::<Vec<_>>();
    if !changed.is_empty() && changed.len() <= MAX_REVIEWED_FILES {
        let checkout = checkout_of(session, task).await?;
        let mut existing = Vec::new();
        for path in changed {
            if let Some(scope) = reviewed_scope(&checkout, path).await
                && !existing.contains(&scope)
            {
                existing.push(scope);
            }
        }
        if !existing.is_empty() {
            return Ok(inherited_scopes(&existing));
        }
    }
    let original = &task.assignment;
    Ok(inherited_scopes(if original.write_scope.is_empty() { &original.read_scope } else { &original.write_scope }))
}

async fn checkout_of(session: &Session, task: &AgentTask) -> Result<std::path::PathBuf, FunctionCallError> {
    let store = session.services.agent_control.task_coordinator().store().ok_or_else(|| {
        FunctionCallError::RespondToModel(crate::agent::task_coordinator::TASK_STORE_UNAVAILABLE.to_string())
    })?;
    store.assignment_checkout(task.assignment.assignment_id).await.map_err(typed_task_store_error)
}

/// The related worker's own checkout when it is not the one the parent works in. Its scopes and
/// edits mean nothing anywhere else.
async fn other_checkout(
    session: &Session,
    task: &AgentTask,
    parent_cwd: &AbsolutePathBuf,
) -> Result<Option<String>, FunctionCallError> {
    let cwd = parent_cwd.to_path_buf();
    let parent = tokio::task::spawn_blocking(move || {
        repository_workspace_id(&get_git_repo_root(&cwd).unwrap_or(cwd)).ok()
    }).await.ok().flatten();
    if parent.as_deref() == Some(task.assignment.workspace_id.as_str()) {
        return Ok(None);
    }
    let checkout = checkout_of(session, task).await?;
    Ok(Some(dunce::simplified(Path::new(&checkout)).to_string_lossy().into_owned()))
}
