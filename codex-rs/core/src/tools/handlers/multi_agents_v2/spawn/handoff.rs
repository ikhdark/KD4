//! What a new worker is given of the work it takes over or reviews, and stopping the worker that
//! still holds that work.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use codex_agent_task_store::AgentTask;
use codex_agent_task_store::AgentTaskBinding;
use codex_agent_task_store::AssignmentRelation;
use codex_agent_task_store::AttemptState;
use codex_agent_task_store::CriterionStatus;
use codex_protocol::ThreadId;
use codex_protocol::protocol::AgentStatus;
use codex_utils_string::truncate_middle_chars;
use serde_json::Value;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::FunctionCallError;
use crate::agent::receipt_text::receipt_handoff;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::handlers::multi_agents_v2::task::stop_and_abandon;

use super::launch::spawn_cancelled;

const PREDECESSOR: &str = "predecessor";
const REVIEW_OF: &str = "review_of";
const MAX_LISTED_FILES: usize = 60;
/// Of one free text, in the complete and in the reduced form.
const TEXT_LIMITS: [usize; 2] = [4_000, 600];
/// How long a stopped worker may take to end its turn.
const STOP_LIMIT: Duration = Duration::from_secs(30);
const PREDECESSOR_STILL_RUNNING: &str =
    "The worker was told to stop, but its turn has not ended, so no second worker was started on the same files. Spawn the same assignment again once it has stopped.";

pub(super) fn taken_over_by(task_name: &str) -> String {
    format!("taken over by {task_name}")
}

/// The attempt that a new worker builds on.
pub(super) struct RelatedWork {
    pub(super) relation: AssignmentRelation,
    agent: Option<String>,
    thread: Option<ThreadId>,
    active: bool,
}

impl RelatedWork {
    pub(super) fn new(relation: AssignmentRelation, binding: Option<AgentTaskBinding>, task: &AgentTask) -> Self {
        Self {
            relation,
            thread: binding.as_ref().and_then(|binding| binding.thread_id.as_deref())
                .and_then(|id| ThreadId::from_string(id).ok()),
            agent: binding.map(|binding| binding.agent_path),
            active: task.current_attempt.state == AttemptState::Active,
        }
    }

    /// Ends the attempt that is being taken over. Afterwards only the new worker owns the work.
    pub(super) async fn stop_predecessor(
        &self,
        session: &Arc<Session>,
        turn: &TurnContext,
        successor: &str,
        cancellation: &CancellationToken,
    ) -> Result<(), FunctionCallError> {
        let AssignmentRelation::TakesOver(target) = self.relation else { return Ok(()) };
        if self.active {
            stop_and_abandon(session, turn, target.assignment_id, Some(target.attempt_id), taken_over_by(successor)).await?;
        }
        // Also for an attempt that had ended: its turn can still be writing its last answer.
        let Some(thread) = self.thread else { return Ok(()) };
        let Ok(mut status) = session.services.agent_control.subscribe_status(thread).await else { return Ok(()) };
        let stopped = status.wait_for(|status| !matches!(status, AgentStatus::PendingInit | AgentStatus::Running));
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(spawn_cancelled()),
            stopped = tokio::time::timeout(STOP_LIMIT, stopped) => if stopped.is_err() {
                return Err(FunctionCallError::RespondToModel(PREDECESSOR_STILL_RUNNING.to_string()));
            },
        }
        // A command that it left running could still write to the files that now change hands.
        session.services.agent_control.end_worker_processes(thread).await;
        Ok(())
    }

    /// The member to add to the launch payload, the most complete version first.
    pub(super) async fn for_new_worker(
        &self,
        session: &Session,
    ) -> (&'static str, Vec<Value>) {
        let name = if self.relation.is_review() { REVIEW_OF } else { PREDECESSOR };
        let versions = self.record(session).await.unwrap_or_else(|error| {
            // The capsule still names the other attempt, and the worker can read it itself.
            tracing::warn!(%error, "could not read the work that a new worker builds on");
            Vec::new()
        });
        (name, versions)
    }

    async fn record(&self, session: &Session) -> codex_agent_task_store::StoreResult<Vec<Value>> {
        let target = self.relation.target();
        let coordinator = session.services.agent_control.task_coordinator();
        // Read again: stopping the predecessor sealed its attempt with the files it changed.
        let task = coordinator.get_agent_task(target.assignment_id, Some(0)).await?;
        let changed = task.receipt.iter().flat_map(|receipt| &receipt.declared_changes)
            .map(|change| change.path.clone()).collect::<Vec<_>>();
        let mut base = json!({
            "agent": self.agent,
            "assignment_id": target.assignment_id,
            "attempt_id": target.attempt_id,
            "changed_files": listed(&changed),
        });
        if self.relation.is_review() {
            return Ok(vec![base]);
        }
        base["state"] = json!(task.current_attempt.state);
        if !task.assignment.dependencies.is_empty() {
            base["dependencies"] = json!(task.assignment.dependencies);
        }
        let notes = match (coordinator.store(), coordinator.root_session_id()) {
            (Some(store), Some(root)) => store
                .get_agent_partial_result(&root, target.assignment_id, Some(target.attempt_id), None)
                .await.ok().and_then(|(_, notes)| notes),
            _ => None,
        };
        let traces = match self.thread {
            Some(thread) => session.services.agent_control.worker_traces(thread, target.attempt_id).await,
            None => Default::default(),
        };
        let checkout = match coordinator.store() {
            Some(store) => store.assignment_checkout(target.assignment_id).await.ok(),
            None => None,
        };
        let files_read = traces.files_read.iter()
            .map(|file| relative_to(checkout.as_deref(), file)).collect::<Vec<_>>();
        if !files_read.is_empty() {
            base["files_read"] = listed(&files_read);
        }
        let versions = TEXT_LIMITS.into_iter().map(|limit| {
            let mut version = base.clone();
            let short = |text: &str| truncate_middle_chars(text.trim(), limit);
            if let Some(receipt) = &task.receipt {
                // An attempt that this takeover ended has only the takeover as its summary.
                if !self.active {
                    version["summary"] = json!(short(&receipt.summary));
                }
                version["criterion_results"] = receipt.criterion_results.iter()
                    .filter(|row| row.status != CriterionStatus::NotRun || row.evidence.is_some())
                    .map(|row| json!({
                        "criterion_id": row.criterion_id,
                        "status": row.status,
                        "evidence": row.evidence.as_deref().map(short),
                    })).collect();
                for (name, rows) in [("blockers", &receipt.blockers), ("risks", &receipt.risks)] {
                    if !rows.is_empty() {
                        version[name] = rows.iter().map(|row| short(row)).collect();
                    }
                }
                if let Some(next) = &receipt.next_action {
                    version["next_action"] = json!(short(next));
                }
            }
            if let Some(notes) = &notes {
                version["notes"] = json!({
                    "version": notes.version,
                    "summary": short(&notes.result.summary),
                    "evidence": short(&notes.result.evidence),
                    "limitations": notes.result.limitations.iter().map(|row| short(row)).collect::<Vec<_>>(),
                });
            }
            // A worker that sealed its own receipt ends with the text of that receipt.
            let repeated = |message: &String| task.receipt.as_ref()
                .is_some_and(|receipt| receipt_handoff(receipt).trim() == message.trim());
            if let Some(message) = traces.last_message.as_ref().filter(|message| !repeated(message)) {
                version["last_message"] = json!(short(message));
            }
            version
        });
        // The bare identity always fits. The worker can read the rest with agent_task/get.
        Ok(versions.chain(std::iter::once(base.clone())).collect())
    }
}

fn listed(files: &[String]) -> Value {
    if files.len() <= MAX_LISTED_FILES {
        return json!(files);
    }
    json!({"first": &files[..MAX_LISTED_FILES], "count": files.len()})
}

fn relative_to(checkout: Option<&Path>, file: &str) -> String {
    checkout
        .and_then(|checkout| Path::new(file).strip_prefix(dunce::simplified(checkout)).ok())
        .map_or_else(|| file.to_string(), |path| path.to_string_lossy().replace('\\', "/"))
}
