//! Settles the report that a worker still owes when it ends its turn: seals the kept one, or asks once.

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::session::Session;
use crate::session::step_context::StepContext;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::handlers::multi_agents_v2::spawn::worker_instructions::receipt_arguments;

use super::{FunctionCallError, SourceCheck, Submitter, kept};

// The first words name the notice in recorded sessions.
const REPORT_MISSING: &str = concat!(
    "Final answer deferred: this assignment has no sealed report, and an answer does not close it. ",
    "Submit it now with agent_task/submit_receipt. The answer you just wrote can be its summary. ",
    "Give each criterion the status that your own results support, and use needs_main or blocked if something is missing. ",
    "Then give the final answer. You are asked only once. The arguments, with your criterion IDs:",
);
const REPORT_REFUSED: &str = "Final answer deferred: the report you submitted is not sealed yet.";
const CALL_ID: &str = "turn-end-report";

/// Present once this turn was asked for its report. The next answer ends the turn.
struct AskedForReport;

/// The request to send instead of accepting the answer, if the worker can still act on one.
pub(crate) async fn settle_owed_report(
    session: &Arc<Session>,
    step: &StepContext,
    tracker: &SharedTurnDiffTracker,
    cancellation: &CancellationToken,
    may_ask: bool,
) -> Option<String> {
    let turn = &step.turn;
    let coordinator = session.services.agent_control.task_coordinator();
    let binding = coordinator.binding_for_turn(turn)?;
    let task = coordinator.get_agent_task(binding.assignment_id, Some(0)).await.ok()?;
    let attempt = &task.current_attempt;
    // Root may have stopped, replaced or settled this attempt meanwhile.
    if attempt.attempt_id != binding.attempt_id || attempt.state.is_terminal() || task.receipt.is_some() {
        return None;
    }
    let may_ask = may_ask && turn.extension_data.get::<AskedForReport>().is_none();
    let mut request = None;
    if let Some(kept) = kept::report(turn, binding.attempt_id) {
        let submitter = Submitter {
            session, step, tracker, call_id: CALL_ID, cancellation,
            // The request below is sent to the model as it is.
            shows_lines: may_ask,
        };
        match submitter.seal(kept.args.clone(), SourceCheck::Required).await {
            Ok(_) => return None,
            Err(error) if may_ask => request = Some(format!("{REPORT_REFUSED} {}", with_next_action(&error))),
            // Its findings are worth more to root than "no report".
            Err(_) => {
                let gaps = kept::report(turn, binding.attempt_id).map_or_else(|| kept.gaps.clone(), |kept| kept.gaps.clone());
                if let Err(error) = submitter.seal(kept.args.clone(), SourceCheck::Unconfirmed(&gaps)).await {
                    tracing::warn!(attempt_id = %binding.attempt_id, %error, "the kept report could not be sealed");
                }
                return None;
            }
        }
    }
    if !may_ask {
        return None;
    }
    turn.extension_data.insert(AskedForReport);
    Some(request.unwrap_or_else(|| {
        let criteria = task.assignment.effective_criteria(attempt.amendment.as_ref());
        format!("{REPORT_MISSING}\n{}", receipt_arguments(criteria.iter().map(|criterion| criterion.id.as_str())))
    }))
}

fn with_next_action(error: &FunctionCallError) -> String {
    match error {
        FunctionCallError::Structured(failure) => format!("{}\n{}", failure.message, failure.safe_next_actions.join("\n")),
        other => other.to_string(),
    }
}
