use std::collections::HashSet;

use codex_app_server::in_process::InProcessClientSender;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::SortDirection;
use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::ThreadReadParams;
use codex_app_server_protocol_types::ThreadReadResponse;
use codex_app_server_protocol_types::ThreadTurnsListParams;
use codex_app_server_protocol_types::ThreadTurnsListResponse;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnCompletedNotification;
use codex_app_server_protocol_types::TurnItemsView;
use codex_app_server_protocol_types::TurnStatus;
use uuid::Uuid;

use crate::event_processor::ItemLifecycle;
use crate::event_processor::MAX_ITEM_ID_BYTES;
use crate::event_processor::authoritative_final_message;
use crate::event_processor::final_message_candidate;
use crate::event_processor::item_lifecycle;
use crate::server::RequestIdSequencer;

const MAX_ITEMS: usize = 4096;

/// Delivery evidence, not a second history store. Overflow and observed lag
/// conservatively keep the authoritative history recovery path.
#[derive(Default)]
pub(crate) struct ExecRecoveryState {
    pending: HashSet<String>,
    completed: HashSet<String>,
    final_item: Option<ThreadItem>,
    uncertain: bool,
}

impl ExecRecoveryState {
    pub(crate) fn mark_gap(&mut self) {
        self.uncertain = true;
    }

    /// Caller filters thread/turn identity before recording delivery evidence.
    pub(crate) fn observe(&mut self, notification: &ServerNotification) {
        if self.uncertain {
            return;
        }
        match notification {
            ServerNotification::ItemStarted(event) => {
                let id = event.item.id();
                if self.completed.contains(id) || self.pending.contains(id) {
                    return; // replay must not reopen a settled identity
                }
                if id.len() > MAX_ITEM_ID_BYTES
                    || self.pending.len() + self.completed.len() >= MAX_ITEMS
                {
                    self.mark_gap();
                } else {
                    self.pending.insert(id.to_owned());
                }
            }
            ServerNotification::ItemCompleted(event) => {
                let item = &event.item;
                let id = item.id();
                if id.len() > MAX_ITEM_ID_BYTES {
                    self.mark_gap();
                    return;
                }
                match item_lifecycle(item) {
                    // A yielded ItemCompleted stays pending only after an observed start.
                    ItemLifecycle::Yielded if self.pending.contains(id) => return,
                    ItemLifecycle::Yielded | ItemLifecycle::Pending => {
                        self.mark_gap();
                        return;
                    }
                    ItemLifecycle::Settled => {}
                }
                if matches!(item, ThreadItem::OmittedTool { .. }) || self.completed.contains(id) {
                    return;
                }
                self.pending.remove(id);
                if self.pending.len() + self.completed.len() >= MAX_ITEMS {
                    self.mark_gap();
                    return;
                }
                self.completed.insert(id.to_owned());
                if let Some((_, rank)) = final_message_candidate(item)
                    && self.final_item.as_ref().and_then(final_message_candidate)
                        .is_none_or(|(_, selected_rank)| rank >= selected_rank)
                {
                    self.final_item = Some(item.clone());
                }
            }
            _ => {}
        }
    }

    /// A complete stream needs no history read. Move only its eligible final
    /// item; leave items_view unchanged because this is not the full history.
    pub(crate) fn backfill_complete_stream(&mut self, notification: &mut ServerNotification) {
        let ServerNotification::TurnCompleted(event) = notification else {
            return;
        };
        if self.uncertain
            || !self.pending.is_empty()
            || !event.turn.items.is_empty()
            || event.turn.status != TurnStatus::Completed
        {
            return;
        }
        let Some(item) = self.final_item.as_ref() else {
            return;
        };
        let message = event
            .timing
            .as_ref()
            .or(event.turn.timing.as_ref())
            .and_then(|timing| timing.final_answer.as_ref())
            .and_then(|answer| answer.message.as_ref());
        let Some((text, _)) = final_message_candidate(item) else {
            return;
        };
        if authoritative_final_message(event).is_some_and(|canonical| canonical != Some(text))
            || message.is_some_and(|receipt| receipt.item_id != item.id() || receipt.text != text)
        {
            return;
        }
        event.turn.items.extend(self.final_item.take());
    }
}

pub(super) async fn recover_completed_turn_items(
    handle: &InProcessClientSender,
    request_ids: &mut RequestIdSequencer,
    completion: &TurnCompletedNotification,
) -> Result<Vec<ThreadItem>, String> {
    const MAX_TURN_PAGES: usize = 4;
    let terminal = &completion.turn;
    let timing = completion.timing.as_ref().or(terminal.timing.as_ref());
    let surfaced_result = completion
        .surfaced_result
        .as_ref()
        .or(terminal.surfaced_result.as_ref());

    let expected_final_item = timing
        .and_then(|timing| timing.final_answer.as_ref())
        .and_then(|answer| answer.message.as_ref());
    let matches_final_item = |turn: &Turn| {
        expected_final_item.is_none_or(|message| turn.items.iter().any(|item| {
            item.id() == message.item_id
                && final_message_candidate(item).is_some_and(|(text, _)| text == message.text)
        }))
    };

    // thread/items/list has a turn ID filter, but item pages alone cannot
    // prove terminal settlement or distinguish same-ID attempts. Use bounded
    // full turn pages from the real history API and validate its turn receipt.
    // The in-process turn/start reserves a fresh v7 ID (no caller-supplied
    // turn ID or replay key). Older IDs retain the compatibility path.
    if matches!(
        terminal.status,
        TurnStatus::Completed | TurnStatus::Failed | TurnStatus::Interrupted
    ) && terminal.completed_at.is_some()
        && Uuid::parse_str(&terminal.id).is_ok_and(|id| id.get_version_num() == 7)
    {
        let mut cursor = None;
        for _ in 0..MAX_TURN_PAGES {
            let Ok(page) = handle
                .request_typed::<ThreadTurnsListResponse>(ClientRequest::ThreadTurnsList {
                    request_id: request_ids.next(),
                    params: ThreadTurnsListParams {
                        thread_id: completion.thread_id.clone(),
                        cursor: cursor.clone(),
                        limit: Some(1),
                        sort_direction: Some(SortDirection::Desc),
                        items_view: Some(TurnItemsView::Full),
                    },
                })
                .await
            else {
                break;
            };
            if page.data.len() > 1 {
                break;
            }
            if let Some(turn) = page.data.into_iter().find(|turn| turn.id == terminal.id) {
                if is_full_terminal_snapshot(&turn, terminal)
                    && !turn.items.is_empty()
                    && turn.error == terminal.error
                    && turn.started_at == terminal.started_at
                    && turn.completed_at == terminal.completed_at
                    && turn.duration_ms == terminal.duration_ms
                    && turn.timing.as_ref() == timing
                    && turn.surfaced_result.as_ref() == surfaced_result
                    && matches_final_item(&turn)
                {
                    return Ok(turn.items);
                }
                // An older page cannot make a mismatched target authoritative.
                break;
            }
            if page.next_cursor.is_none() || page.next_cursor == cursor {
                break;
            }
            cursor = page.next_cursor;
        }
    }

    // Keep the legacy compatibility read when the bounded API is unavailable,
    // lacks matching terminal metadata, or did not reach the target in budget.
    let response = handle
        .request_typed::<ThreadReadResponse>(ClientRequest::ThreadRead {
            request_id: request_ids.next(),
            params: ThreadReadParams {
                thread_id: completion.thread_id.clone(),
                include_turns: true,
            },
        })
        .await
        .map_err(|error| format!("thread/read: {error}"))?;
    if response.thread.id != completion.thread_id {
        return Err("thread/read returned a different thread".to_owned());
    }
    // A legacy history projection may omit supplemental metadata, but a
    // contradiction or ambiguous match cannot authorize recovered output.
    let mut matching = response.thread.turns.into_iter().filter(|turn| turn.id == terminal.id);
    match (matching.next(), matching.next()) {
        (Some(turn), None)
            if is_full_terminal_snapshot(&turn, terminal)
                && compatible_field(turn.started_at.as_ref(), terminal.started_at.as_ref())
                && compatible_field(turn.completed_at.as_ref(), terminal.completed_at.as_ref())
                && compatible_field(turn.duration_ms.as_ref(), terminal.duration_ms.as_ref())
                && compatible_field(turn.error.as_ref(), terminal.error.as_ref())
                && compatible_field(turn.timing.as_ref(), timing)
                && compatible_field(turn.surfaced_result.as_ref(), surfaced_result)
                && matches_final_item(&turn) =>
        {
            Ok(turn.items)
        }
        _ => Err(format!(
            "thread/read did not contain a unique full snapshot matching terminal turn {}",
            terminal.id
        )),
    }
}

/// Returns true only when `exec` can safely recover missing turn items from
/// rollout-backed thread history.
pub(super) fn should_backfill_turn_completed_items(notification: &ServerNotification) -> bool {
    let ServerNotification::TurnCompleted(payload) = notification else {
        return false;
    };

    payload.turn.status != TurnStatus::InProgress && payload.turn.items.is_empty()
}

fn is_full_terminal_snapshot(candidate: &Turn, terminal: &Turn) -> bool {
    candidate.id == terminal.id
        && candidate.status == terminal.status
        && candidate.items_view == TurnItemsView::Full
}

fn compatible_field<T: PartialEq>(candidate: Option<&T>, terminal: Option<&T>) -> bool {
    match (candidate, terminal) {
        (Some(candidate), Some(terminal)) => candidate == terminal,
        _ => true,
    }
}
