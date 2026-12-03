use std::collections::HashMap;
use std::collections::HashSet;

use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::TurnStatus;

use crate::event_processor::EvidenceDigest;
use crate::event_processor::authoritative_final_message;
use crate::event_processor::final_message_candidate;
use crate::event_processor::item_is_in_progress;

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
                    ThreadItem::Plan { text, .. } if text.is_empty() => return,
                    ThreadItem::Plan { text, .. } => Some(EvidenceDigest::of_text(text)),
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

