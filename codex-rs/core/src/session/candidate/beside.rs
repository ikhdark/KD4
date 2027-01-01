//! Owns whether a turn stands beside the open work, so that its answer does not wait for that work.

use super::Session;
use super::TurnContext;
use crate::plan_store::PlanExecutionSnapshot;
use crate::session::TurnInput;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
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

fn asks(text: &str) -> bool {
    text.contains(['?', '？'])
}

/// The last answer ended with a question, which the user can answer in any words and language.
async fn was_asked(session: &Session) -> bool {
    let history = session.clone_history().await;
    let last = history.raw_items().iter().rev().find_map(|item| match item {
        ResponseItem::Message { role, content, .. } if role == "assistant" => content.iter().rev().find_map(|part| match part {
            ContentItem::OutputText { text } => Some(text.trim_end()),
            _ => None,
        }),
        _ => None,
    });
    last.and_then(|text| text.lines().next_back()).is_some_and(|line| {
        line.trim_end_matches(|end: char| !end.is_alphanumeric() && !asks(end.encode_utf8(&mut [0; 4]))).ends_with(['?', '？'])
    })
}

pub(crate) async fn remember_start(
    session: &Session, turn: &TurnContext, input: &[TurnInput], plan: Option<&PlanExecutionSnapshot>,
) {
    let user_message = input.iter()
        .any(|input| matches!(input, TurnInput::UserInput { content, .. } if !content.is_empty()));
    let other_work = input.iter().any(|input| match input {
        TurnInput::UserInput { content, .. } => content.iter().any(resumes_work),
        TurnInput::ResponseItem(_) | TurnInput::InterAgentCommunication(_) => true,
        TurnInput::AdditionalContext { .. } | TurnInput::InternalResponseItem(_) => false,
    });
    if !user_message || other_work {
        return;
    }
    let has_question = input.iter().any(|input| matches!(input, TurnInput::UserInput { content, .. }
        if content.iter().any(|part| matches!(part, UserInput::Text { text, .. } if asks(text)))));
    let was_cut_off = turn.extension_data.get::<super::Inherited>().is_some_and(|work| work.was_cut_off);
    if has_question || !was_cut_off && !was_asked(session).await {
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
    start.plan_progress == plan.map(|plan| plan.progress_revision)
}
