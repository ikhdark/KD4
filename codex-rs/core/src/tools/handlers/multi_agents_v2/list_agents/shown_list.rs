//! Remembers the last list that this turn was shown, so that a repeated call only says that nothing changed.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::PoisonError;

use codex_protocol::models::ResponseItem;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

struct Shown {
    call_id: String,
    revision: String,
}

/// By path prefix.
#[derive(Default)]
struct ShownLists(Mutex<HashMap<Option<String>, Shown>>);

/// The revision of the earlier list, if the model can still see that list.
pub(super) async fn still_in_context(session: &Session, turn: &TurnContext, prefix: &Option<String>) -> Option<String> {
    let lists = turn.extension_data.get_or_init(ShownLists::default);
    let (call, revision) = lists.0.lock().unwrap_or_else(PoisonError::into_inner)
        .get(prefix).map(|shown| (shown.call_id.clone(), shown.revision.clone()))?;
    let state = session.state.lock().await;
    state.history.raw_items().iter().rev()
        .any(|item| matches!(item, ResponseItem::FunctionCallOutput { call_id, .. } if *call_id == call))
        .then_some(revision)
}

pub(super) fn remember(turn: &TurnContext, prefix: Option<String>, call_id: String, revision: String) {
    turn.extension_data.get_or_init(ShownLists::default)
        .0.lock().unwrap_or_else(PoisonError::into_inner)
        .insert(prefix, Shown { call_id, revision });
}
