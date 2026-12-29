//! Bounded live-only prefixes for a newly attaching observer. Completed items
//! remain owned by history; these notifications seed the ordinary live consumer,
//! never its completed-item replay path.
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_projection::stream_item_event_to_server_notification;
use codex_protocol::ThreadId;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::EventMsg;
use std::collections::HashSet;

const MAX_PREFIX_BYTES: usize = 1024 * 1024;
const MAX_PREFIX_EVENTS: usize = 256;
const PLAN_OR_DIFF_NOT_REPLAYED: &str =
    "The plan or the diff of the running turn is too large to show here after reconnecting. Its next update shows it again.";
const OUTPUT_PARTLY_REPLAYED: &str =
    "Part of the running output was too long to keep for reconnecting and is missing here. Each item shows its full text once it completes.";

#[derive(Default)]
pub(super) struct ActiveStreamReplay {
    turn_id: Option<String>,
    entries: Vec<Entry>,
    bytes: usize,
    incomplete_items: HashSet<String>,
    untracked_incomplete: bool,
    // Separate latest-only slots: a large diff must not evict live text.
    plan: Option<Result<Box<ServerNotification>, ()>>,
    diff: Option<Result<Box<ServerNotification>, ()>>,
}

struct Entry {
    notification: ServerNotification,
    bytes: usize,
}

impl Entry {
    fn item_id(&self) -> &str {
        match &self.notification {
            ServerNotification::ItemStarted(started) => started.item.id(),
            ServerNotification::AgentMessageDelta(delta) => &delta.item_id,
            ServerNotification::ReasoningSummaryTextDelta(delta) => &delta.item_id,
            ServerNotification::ReasoningTextDelta(delta) => &delta.item_id,
            ServerNotification::ReasoningSummaryPartAdded(part) => &part.item_id,
            _ => unreachable!("only active textual items are retained"),
        }
    }
}

impl ActiveStreamReplay {
    fn mark_incomplete(&mut self, item_id: &str) {
        // Keep recovery identity retention bounded even for malformed or very
        // numerous unfinished items. The conservative fallback lasts one turn.
        if item_id.len() > MAX_PREFIX_BYTES / MAX_PREFIX_EVENTS
            || self.incomplete_items.len() >= MAX_PREFIX_EVENTS
        {
            self.untracked_incomplete = true;
        } else {
            self.incomplete_items.insert(item_id.to_owned());
        }
    }

    pub(super) fn track(&mut self, thread_id: ThreadId, turn_id: &str, event: &EventMsg) {
        if matches!(event, EventMsg::TurnStarted(_)) {
            *self = Self {
                turn_id: Some(turn_id.to_owned()),
                ..Self::default()
            };
            return;
        }
        if matches!(event, EventMsg::ThreadRolledBack(_))
            || (self.turn_id.as_deref() == Some(turn_id)
                && matches!(event, EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_)))
        {
            *self = Self::default();
            return;
        }
        if self.turn_id.as_deref() != Some(turn_id) {
            return;
        }
        if let EventMsg::ItemCompleted(completed) = event {
            if completed.thread_id != thread_id || completed.turn_id != turn_id {
                return;
            }
            let id = completed.item.id();
            self.incomplete_items.remove(&id);
            self.entries.retain(|entry| entry.item_id() != id);
            self.bytes = self.entries.iter().map(|entry| entry.bytes).sum();
            return;
        }
        if self.untracked_incomplete {
            return;
        }
        // Scoped events must agree with the listener and active turn. A
        // summary boundary has no scope of its own; bind it to the reasoning
        // item started by the canonical lifecycle in this prefix.
        let owns_event = |thread: &str, turn: &str| {
            ThreadId::from_string(thread).ok() == Some(thread_id) && turn == turn_id
        };
        let (item_id, valid_owner, text_bytes) = match event {
            EventMsg::ItemStarted(started) => {
                let (item_id, text_bytes) = match &started.item {
                    TurnItem::AgentMessage(item) => {
                        let text_bytes = item.content.iter().fold(0usize, |bytes, content| {
                            match content {
                                AgentMessageContent::Text { text } => bytes.saturating_add(text.len()),
                            }
                        });
                        let interruption = item.interruption.as_ref().map_or(0, String::len);
                        (&item.id, text_bytes.saturating_add(interruption))
                    }
                    TurnItem::Reasoning(item) => (
                        &item.id,
                        item.summary_text
                            .iter()
                            .chain(&item.raw_content)
                            .fold(0usize, |bytes, text| bytes.saturating_add(text.len())),
                    ),
                    _ => return,
                };
                (
                    item_id,
                    started.thread_id == thread_id && started.turn_id == turn_id,
                    text_bytes,
                )
            }
            EventMsg::AgentMessageContentDelta(delta) => (
                &delta.item_id,
                owns_event(&delta.thread_id, &delta.turn_id),
                delta.delta.len(),
            ),
            EventMsg::ReasoningContentDelta(delta) => (
                &delta.item_id,
                owns_event(&delta.thread_id, &delta.turn_id),
                delta.delta.len(),
            ),
            EventMsg::ReasoningRawContentDelta(delta) => (
                &delta.item_id,
                owns_event(&delta.thread_id, &delta.turn_id),
                delta.delta.len(),
            ),
            EventMsg::AgentReasoningSectionBreak(part) => {
                let owner = self.entries.iter().any(|entry| {
                    matches!(
                        &entry.notification,
                        ServerNotification::ItemStarted(started)
                            if matches!(
                                &started.item,
                                codex_app_server_protocol_types::ThreadItem::Reasoning { id, .. }
                                    if id == &part.item_id
                            )
                    )
                });
                (&part.item_id, owner, 0)
            }
            _ => return,
        };
        if self.incomplete_items.contains(item_id) {
            return;
        }
        if !valid_owner {
            self.mark_incomplete(item_id);
            return;
        }
        // Merging can remove envelope bytes but never text bytes: reject
        // obviously oversized content without creating the owned event.
        let remaining = MAX_PREFIX_BYTES.saturating_sub(self.bytes);
        if item_id.len() > MAX_PREFIX_BYTES || text_bytes > remaining {
            self.mark_incomplete(item_id);
            return;
        }
        // Adjacent deltas append directly from the borrowed event. Measure
        // the escaped text exactly, excluding its surrounding JSON quotes.
        if let Some(last) = self.entries.last_mut()
            && let Some((target, suffix)) = merge_text(&mut last.notification, event)
        {
            let additional = bounded_size(suffix).saturating_sub(2);
            if additional > MAX_PREFIX_BYTES.saturating_sub(self.bytes) {
                self.mark_incomplete(item_id);
                return;
            }
            target.push_str(suffix);
            last.bytes += additional;
            self.bytes += additional;
            return;
        }
        // A new entry, unlike a merge, must also encode its item and turn
        // identities.
        if self.entries.len() >= MAX_PREFIX_EVENTS
            || text_bytes.saturating_add(item_id.len()).saturating_add(turn_id.len())
                > remaining
        {
            self.mark_incomplete(item_id);
            return;
        }
        let Some(notification) =
            stream_item_event_to_server_notification(event.clone(), &thread_id.to_string(), turn_id)
        else {
            self.mark_incomplete(item_id);
            return;
        };
        let bytes = bounded_size(&notification);
        if bytes > remaining {
            self.mark_incomplete(item_id);
            return;
        }
        self.entries.push(Entry { notification, bytes });
        self.bytes += bytes;
    }

    pub(super) fn note_turn_snapshot(&mut self, notification: &ServerNotification) {
        let (turn_id, slot) = match notification {
            ServerNotification::TurnPlanUpdated(update) => (&update.turn_id, &mut self.plan),
            ServerNotification::TurnDiffUpdated(update) => (&update.turn_id, &mut self.diff),
            _ => return,
        };
        if self.turn_id.as_ref() == Some(turn_id) {
            // Replace even on overflow: an earlier snapshot is now stale.
            *slot = Some(if bounded_size(notification) <= MAX_PREFIX_BYTES {
                Ok(Box::new(notification.clone()))
            } else {
                Err(())
            });
        }
    }

    pub(super) fn snapshot(&self, active_turn_id: Option<&str>) -> Vec<ServerNotification> {
        if !self.is_active_turn(active_turn_id) {
            return Vec::new();
        }
        let mut notifications = self
            .entries
            .iter()
            .map(|entry| {
                let mut notification = entry.notification.clone();
                if let ServerNotification::AgentMessageDelta(delta) = &mut notification {
                    delta.replayed = true;
                }
                notification
            })
            .collect::<Vec<_>>();
        let mut partial_snapshot = false;
        for snapshot in [&self.plan, &self.diff].into_iter().flatten() {
            match snapshot {
                Ok(notification) => notifications.push(notification.as_ref().clone()),
                Err(()) => partial_snapshot = true,
            }
        }
        if partial_snapshot {
            notifications.push(ServerNotification::ConfigWarning(codex_app_server_protocol_types::ConfigWarningNotification {
                summary: PLAN_OR_DIFF_NOT_REPLAYED.into(),
                details: self.turn_id.as_ref().map(|id| format!("turn_id: {id}")), path: None, range: None,
            }));
        }
        if self.untracked_incomplete || !self.incomplete_items.is_empty() {
            notifications.push(ServerNotification::ConfigWarning(codex_app_server_protocol_types::ConfigWarningNotification {
                summary: OUTPUT_PARTLY_REPLAYED.into(),
                details: self.turn_id.as_ref().map(|id| format!("turn_id: {id}")), path: None, range: None,
            }));
        }
        notifications
    }

    pub(super) fn is_active_turn(&self, active_turn_id: Option<&str>) -> bool {
        active_turn_id.is_some() && self.turn_id.as_deref() == active_turn_id
    }
}

fn merge_text<'a, 'b>(
    left: &'a mut ServerNotification,
    right: &'b EventMsg,
) -> Option<(&'a mut String, &'b str)> {
    match (left, right) {
        (ServerNotification::AgentMessageDelta(a), EventMsg::AgentMessageContentDelta(b))
            if a.item_id == b.item_id =>
        {
            Some((&mut a.delta, &b.delta))
        }
        (ServerNotification::ReasoningSummaryTextDelta(a), EventMsg::ReasoningContentDelta(b))
            if a.item_id == b.item_id && a.summary_index == b.summary_index =>
        {
            Some((&mut a.delta, &b.delta))
        }
        (ServerNotification::ReasoningTextDelta(a), EventMsg::ReasoningRawContentDelta(b))
            if a.item_id == b.item_id && a.content_index == b.content_index =>
        {
            Some((&mut a.delta, &b.delta))
        }
        _ => None,
    }
}

fn bounded_size(value: &(impl serde::Serialize + ?Sized)) -> usize {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            if self.0 > MAX_PREFIX_BYTES {
                return Err(std::io::Error::other("prefix budget exceeded"));
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    if serde_json::to_writer(&mut counter, value).is_err() {
        MAX_PREFIX_BYTES + 1
    } else {
        counter.0
    }
}

