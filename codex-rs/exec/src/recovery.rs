use std::collections::HashMap;
use std::collections::HashSet;

use codex_app_server_client::InProcessAppServerRequestHandle;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::SortDirection;
use codex_app_server_protocol::Thread as AppServerThread;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::ThreadReadParams;
use codex_app_server_protocol::ThreadReadResponse;
use codex_app_server_protocol::ThreadTurnsListParams;
use codex_app_server_protocol::ThreadTurnsListResponse;
use codex_app_server_protocol::TurnCompletedNotification;
use codex_app_server_protocol::TurnItemsView;
use codex_app_server_protocol::TurnStatus;
use uuid::Uuid;

use crate::event_processor::authoritative_final_message;
use crate::event_processor::final_message_candidate;
use crate::event_processor::item_is_in_progress;
use crate::server::RequestIdSequencer;

const MAX_ITEMS: usize = 4096;
const MAX_ITEM_ID_BYTES: usize = 512;

/// Delivery evidence, not a second history store. Overflow and observed lag
/// conservatively keep the authoritative history recovery path.
#[derive(Default)]
pub(crate) struct ExecRecoveryState {
    pending: HashSet<String>,
    completed: HashMap<String, Option<[u8; 32]>>,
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
                if self.completed.contains_key(id) || self.pending.contains(id) {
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
                if item_is_in_progress(item) {
                    // Code-mode yield is emitted as ItemCompleted, but remains
                    // pending. Only an observed start validates the transition.
                    if !self.pending.contains(id)
                        || !matches!(item, ThreadItem::DynamicToolCall { namespace, tool, arguments, .. }
                            if namespace.as_deref() == Some("codex.internal")
                                && tool == "code_mode_cell"
                                && arguments.get("state").and_then(serde_json::Value::as_str) == Some("yielded"))
                    {
                        self.mark_gap();
                    }
                    return;
                }
                let revision = match item {
                    ThreadItem::OmittedTool { .. } => return,
                    _ => None,
                };
                if self.completed.get(id) == Some(&revision) {
                    return; // immutable replay, or an unchanged plan
                }
                self.pending.remove(id);
                if !self.completed.contains_key(id)
                    && self.pending.len() + self.completed.len() >= MAX_ITEMS
                {
                    self.mark_gap();
                    return;
                }
                self.completed.insert(id.to_owned(), revision);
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
    handle: &InProcessAppServerRequestHandle,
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
                if turn.items_view == TurnItemsView::Full
                    && !turn.items.is_empty()
                    && turn.status == terminal.status
                    && turn.error == terminal.error
                    && turn.started_at == terminal.started_at
                    && turn.completed_at == terminal.completed_at
                    && turn.duration_ms == terminal.duration_ms
                    && turn.timing.as_ref() == timing
                    && turn.surfaced_result.as_ref() == surfaced_result
                    && timing
                        .and_then(|timing| timing.final_answer.as_ref())
                        .and_then(|answer| answer.message.as_ref())
                        .is_none_or(|message| turn.items.iter().any(|item| {
                            item.id() == message.item_id
                                && final_message_candidate(item)
                                    .is_some_and(|(text, _)| text == message.text)
                        }))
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
    turn_items_for_thread(response.thread, &terminal.id)
        .ok_or_else(|| format!("thread/read did not contain completed turn {}", terminal.id))
}

/// Returns true only when `exec` can safely recover missing turn items from
/// rollout-backed thread history.
pub(super) fn should_backfill_turn_completed_items(notification: &ServerNotification) -> bool {
    let ServerNotification::TurnCompleted(payload) = notification else {
        return false;
    };

    payload.turn.items.is_empty()
}

fn turn_items_for_thread(thread: AppServerThread, turn_id: &str) -> Option<Vec<ThreadItem>> {
    thread
        .turns
        .into_iter()
        .find(|turn| turn.id == turn_id)
        .map(|turn| turn.items)
}
