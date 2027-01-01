//! Owns telling the user that a finished answer is still being checked, or was sent back.

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use tokio_util::sync::DropGuard;

use crate::output_item_completion::DeferredFinalOutput;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

use super::answer_delivery::TurnOutputState;
use super::client_notice;

/// Most checks end well before this, and then nothing is said.
const SLOW_CHECK: Duration = Duration::from_secs(10);

const STILL_CHECKING: &str = "The answer is written. KD4 is still checking it before showing it.";
const WAITS_FOR_CHECK: &str = "The answer is written. KD4 waits for a check that is still running before showing it; a message from you ends the wait:";

/// The running checks that the held answer waits for.
pub(super) struct AnswerWaitsFor(pub(super) String);

pub(super) const NEEDS_RUN: &str =
    "An answer is written, but the changed code has not been seen running. KD4 asked for that first.";
pub(super) const NEEDS_OPEN_WORK: &str =
    "An answer is written, but steps of the plan are still open. KD4 asked to finish them first.";
pub(super) const NEEDS_CHECK_RESULT: &str =
    "An answer is written, but a check that it depends on had no result yet. KD4 asked for that first.";

pub(super) const NEEDS_CURRENT_CHECK: &str =
    "An answer is written, but files changed while a check in it was running. KD4 asked to look at that first.";

/// For the model. Without it, a second answer often drops what the first one said, above all its
/// open points, as if the user had read them.
const ANSWER_NOT_SEEN: &str = concat!(
    "The user has not seen that answer: the next one replaces it. ",
    "Keep everything in it that is still true, above all what is open or unverified.",
);

/// The notice that sends a finished answer back.
pub(super) fn sent_back(notice: String) -> String {
    format!("{notice}\n{ANSWER_NOT_SEEN}")
}

/// Marks the answer as held until the next request, and says so if that takes long.
/// The caller never waits for this: dropping the guard ends it.
pub(super) fn begin(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    output: &TurnOutputState,
) -> Option<DropGuard> {
    let answer = output.answer_message()?;
    turn_context.extension_data.get::<DeferredFinalOutput>()?.hold(Some(answer.clone()));
    if turn_context.session_source.is_non_root_agent() {
        return None;
    }
    let ended = CancellationToken::new();
    let guard = ended.clone().drop_guard();
    let (sess, turn_context) = (Arc::clone(sess), Arc::clone(turn_context));
    tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = ended.cancelled() => {}
            _ = tokio::time::sleep(SLOW_CHECK) => {
                // A stopped turn has shown the answer already, while its check winds down.
                if turn_context.extension_data.get::<DeferredFinalOutput>().is_some_and(|held| held.is_held()) {
                    let text = match turn_context.extension_data.get::<AnswerWaitsFor>() {
                        Some(checks) => format!("{WAITS_FOR_CHECK} {}", checks.0),
                        None => STILL_CHECKING.to_owned(),
                    };
                    client_notice::show(&sess, &turn_context, text).await;
                }
            }
        }
    });
    Some(guard)
}

/// The refused answer itself stays hidden: the next one replaces it.
pub(super) async fn tell_refusal(sess: &Session, turn_context: &TurnContext, reason: &str) {
    if !turn_context.session_source.is_non_root_agent() {
        client_notice::show(sess, turn_context, reason.to_owned()).await;
    }
}
