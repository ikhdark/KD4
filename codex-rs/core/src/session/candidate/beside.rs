//! Owns whether a turn stands beside the open work, so that its answer does not wait for that work.

use super::Session;
use super::TurnContext;
use crate::plan_store::PlanExecutionSnapshot;
use crate::session::TurnInput;
use codex_protocol::user_input::UserInput;

/// A user message, and nothing else, started this turn, and it has neither changed a file nor run
/// a command so far.
struct Untouched {
    plan_progress: Option<String>,
}

/// A direct request to resume is about the unfinished work even if the model
/// answers immediately. Do not match quoted instructions or questions about it.
fn resumes_work(input: &UserInput) -> bool {
    let UserInput::Text { text, .. } = input else { return false };
    let mut words = text.split_whitespace().map(|word| word.trim_end_matches([',', '.', '!']));
    let mut first = words.next().unwrap_or_default();
    if first.eq_ignore_ascii_case("please") {
        first = words.next().unwrap_or_default();
    }
    first.eq_ignore_ascii_case("continue") || first.eq_ignore_ascii_case("resume")
        || first.eq_ignore_ascii_case("go") && words.next().is_some_and(|word| word.eq_ignore_ascii_case("on"))
}

pub(crate) fn remember_start(turn: &TurnContext, input: &[TurnInput], plan: Option<&PlanExecutionSnapshot>) {
    let user_message = input.iter()
        .any(|input| matches!(input, TurnInput::UserInput { content, .. } if !content.is_empty()));
    let other_work = input.iter().any(|input| match input {
        TurnInput::UserInput { content, .. } => content.iter().any(resumes_work),
        TurnInput::ResponseItem(_) | TurnInput::InterAgentCommunication(_) => true,
        TurnInput::AdditionalContext { .. } | TurnInput::InternalResponseItem(_) => false,
    });
    if user_message && !other_work {
        turn.extension_data.insert(Untouched { plan_progress: plan.map(|plan| plan.progress_revision.clone()) });
    }
}

/// Steering, a worker's report, a patch or a command can concern the open work.
///
/// Any command counts, even one that only reads: a turn that continues the work often changes the
/// plan or a file late, but runs a command early. One that stops after nothing but file reads
/// cannot be told from a question, and is delivered like one.
pub(crate) fn may_continue_work(turn: &TurnContext) {
    turn.extension_data.remove::<Untouched>();
}

pub(crate) async fn is_beside(session: &Session, turn: &TurnContext) -> bool {
    let Some(start) = turn.extension_data.get::<Untouched>() else { return false };
    let plan = session.services.plan_store.execution_snapshot().await;
    start.plan_progress == plan.map(|plan| plan.progress_revision.clone())
}
