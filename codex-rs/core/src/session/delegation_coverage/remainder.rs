//! Owns what workers that ended without finishing left to the root, until its answer accounts for it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::PoisonError;

use codex_agent_task_store::AgentTask;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::AttemptState;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::ResponseItem;
use serde_json::Value;
use serde_json::json;

use crate::agent_communication::completion::carried_attempt;
use crate::session::Session;

const MAX_CHARS: usize = 1_200;
const DELIVERED_UNFINISHED: &str = "Delivered, not completed. What it left open is the root's:";
const ABANDONED: &str = "Delivered, not completed: the root ended this attempt.";
const EVIDENCE_MOVED: &str = "a source or prerequisite behind its receipt has changed since";
// The first words name the notice in recorded sessions.
const ASK: &str = concat!(
    "Final answer deferred: these workers ended without finishing, and the answer names none of them. ",
    "Finish what they left open if it is in scope. Where you have already done so or it does not apply, give the same answer again. ",
    "Otherwise say in the answer what stays open and why. You are asked only once:",
);

#[derive(Default)]
struct Remainders(Mutex<Owed>);

#[derive(Default)]
struct Owed {
    /// By assignment, so that a correction replaces what its first attempt left.
    rows: BTreeMap<AssignmentId, Remainder>,
    /// Attempts that an answer was already checked against. Closing a delivery row can fail and
    /// run again, which must not ask a second time.
    settled: BTreeSet<AttemptId>,
    /// Ended attempts that the root looked up itself. A compaction can drop the message with a result.
    looked_up: BTreeSet<AttemptId>,
}

struct Remainder {
    attempt: AttemptId,
    worker: String,
    open: Value,
}

impl Session {
    fn remainders(&self) -> std::sync::Arc<Remainders> {
        self.services.session_extension_data.get_or_init(Remainders::default)
    }

    /// Whether the root has read how this ended attempt went, or ended it itself.
    pub(super) async fn has_result_of(&self, task: &AgentTask) -> bool {
        task.current_attempt.state == AttemptState::Abandoned
            || self.has_read_result(task.current_attempt.attempt_id).await
    }

    /// The root has read the record of this ended attempt.
    pub(crate) fn note_result_looked_up(&self, attempt: AttemptId) {
        self.remainders().0.lock().unwrap_or_else(PoisonError::into_inner).looked_up.insert(attempt);
    }

    async fn has_read_result(&self, attempt: AttemptId) -> bool {
        if self.remainders().0.lock().unwrap_or_else(PoisonError::into_inner).looked_up.contains(&attempt) {
            return true;
        }
        self.clone_history().await.raw_items().iter().any(|item| match item {
            ResponseItem::AgentMessage { content, .. } => content.iter().any(|part| matches!(
                part, AgentMessageInputContent::InputText { text } if carried_attempt(text, attempt).is_some()
            )),
            _ => false,
        })
    }

    /// For a follow-up whose attempt ended unfinished. False while the root has not read its result.
    pub(super) async fn accept_unfinished(&self, assignment: AssignmentId, attempt: AttemptId) -> bool {
        let coordinator = self.services.agent_control.task_coordinator();
        match coordinator.get_agent_task(assignment, Some(0)).await {
            // A later attempt answers for the work now.
            Ok(task) if task.current_attempt.attempt_id != attempt => true,
            Ok(task) => {
                let has_result = self.has_result_of(&task).await;
                if has_result {
                    self.owe_remainder(&task);
                }
                has_result
            }
            Err(_) => false,
        }
    }

    /// Records what the attempt left open and returns the evidence that closes its delivery row.
    pub(super) fn owe_remainder(&self, task: &AgentTask) -> String {
        if task.current_attempt.state == AttemptState::Abandoned {
            self.drop_remainder(task.assignment.assignment_id);
            return ABANDONED.to_string();
        }
        let open = left_open(task);
        let coordinator = self.services.agent_control.task_coordinator();
        let worker = coordinator.binding_for_assignment(task.assignment.assignment_id)
            .map_or_else(|| task.assignment.assignment_id.to_string(), |binding| binding.agent_path);
        let evidence = format!(
            "{DELIVERED_UNFINISHED} {}",
            codex_utils_string::truncate_middle_chars(&open.to_string(), MAX_CHARS),
        );
        let remainders = self.remainders();
        let mut owed = remainders.0.lock().unwrap_or_else(PoisonError::into_inner);
        let attempt = task.current_attempt.attempt_id;
        if !owed.settled.contains(&attempt) {
            owed.rows.insert(task.assignment.assignment_id, Remainder { attempt, worker, open });
        }
        evidence
    }

    /// Another worker or attempt has the work now, or the root gave it up.
    pub(crate) fn drop_remainder(&self, assignment: AssignmentId) {
        self.remainders().0.lock().unwrap_or_else(PoisonError::into_inner).rows.remove(&assignment);
    }

    /// What to ask instead of accepting this answer. It is asked once, so the caller owes the
    /// request a generation. An answer that names a worker accounts for what it left.
    pub(crate) fn unanswered_remainders(&self, answer: &str) -> Option<String> {
        let remainders = self.remainders();
        let mut owed = remainders.0.lock().unwrap_or_else(PoisonError::into_inner);
        let rows = std::mem::take(&mut owed.rows);
        owed.settled.extend(rows.values().map(|row| row.attempt));
        drop(owed);
        let rows = rows.into_values()
            .filter(|row| !names(answer, &row.worker))
            .map(|row| json!({"worker": row.worker, "left_open": row.open}))
            .collect::<Vec<_>>();
        (!rows.is_empty()).then(|| format!("{ASK}\n{}", Value::from(rows)))
    }
}

fn names(answer: &str, worker: &str) -> bool {
    let name = worker.rsplit('/').next().unwrap_or(worker);
    !name.is_empty() && answer.contains(name)
}

fn left_open(task: &AgentTask) -> Value {
    let criteria = task.assignment.effective_criteria(task.current_attempt.amendment.as_ref());
    let unmet = criteria.iter().map(|criterion| criterion.id.as_str())
        .filter(|id| !task.criterion_is_satisfied(id)).collect::<BTreeSet<_>>();
    let receipt = task.receipt.as_ref();
    let mut open = json!({"state": task.current_attempt.state});
    if !unmet.is_empty() {
        open["criteria_not_met"] = json!(unmet);
    }
    if let Some(blockers) = receipt.map(|receipt| &receipt.blockers).filter(|blockers| !blockers.is_empty()) {
        open["blockers"] = json!(blockers);
    }
    if let Some(next) = receipt.and_then(|receipt| receipt.next_action.as_ref()) {
        open["next_action"] = json!(next);
    }
    if task.current_attempt.state == AttemptState::Completed {
        open["note"] = EVIDENCE_MOVED.into();
    }
    open
}