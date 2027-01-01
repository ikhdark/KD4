//! Owns the index of a live thread's terminal events and accepted inputs.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;

use codex_app_server_protocol_projection::PackedTiming;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_rollout::ensure_rollout_source_integrity;

use super::LiveThread;
use crate::ThreadStoreError;
use crate::StoredThreadHistory;
use crate::ThreadStoreResult;

pub(super) struct TerminalEventIndex {
    // The append owner takes the reducer while the pending fence is set.
    pub(super) data: Option<TerminalEventData>,
    trusted: bool,
    pending_terminal_appends: usize,
    revision: u64,
}

impl TerminalEventIndex {
    pub(super) fn new(data: TerminalEventData) -> Self {
        Self {
            data: Some(data),
            trusted: true,
            pending_terminal_appends: 0,
            revision: 0,
        }
    }

    fn trusted_data(&self) -> Option<&TerminalEventData> {
        if self.trusted && self.pending_terminal_appends == 0 {
            self.data.as_ref()
        } else {
            None
        }
    }

    // Outer None means the index needs recovery; inner None is a trusted miss.
    fn trusted_event(&self, turn_id: &str) -> Option<ThreadStoreResult<Option<Arc<StoredTerminal>>>> {
        Some(self.trusted_data()?.terminal_event(turn_id))
    }
}

/// A terminal event whose timing is kept packed.
struct StoredTerminal {
    event: EventMsg,
    timing: Option<PackedTiming>,
}

impl StoredTerminal {
    fn new(event: &EventMsg) -> Self {
        // Name every field, so that no copy of the decoded timing is made.
        let (event, timing) = match event {
            EventMsg::TurnComplete(event) => (
                EventMsg::TurnComplete(TurnCompleteEvent {
                    turn_id: event.turn_id.clone(),
                    last_agent_message: event.last_agent_message.clone(),
                    surfaced_result: event.surfaced_result.clone(),
                    error: event.error.clone(),
                    completed_at: event.completed_at,
                    duration_ms: event.duration_ms,
                    time_to_first_token_ms: event.time_to_first_token_ms,
                    timing: None,
                }),
                event.timing.as_deref(),
            ),
            EventMsg::TurnAborted(event) => (
                EventMsg::TurnAborted(TurnAbortedEvent {
                    turn_id: event.turn_id.clone(),
                    reason: event.reason.clone(),
                    completed_at: event.completed_at,
                    duration_ms: event.duration_ms,
                    timing: None,
                }),
                event.timing.as_deref(),
            ),
            event => (event.clone(), None),
        };
        Self { event, timing: timing.map(PackedTiming::new) }
    }

    fn event(&self) -> EventMsg {
        let mut event = self.event.clone();
        if let EventMsg::TurnComplete(TurnCompleteEvent { timing, .. })
        | EventMsg::TurnAborted(TurnAbortedEvent { timing, .. }) = &mut event
        {
            *timing = self.timing.as_ref().and_then(PackedTiming::timing).map(Box::new);
        }
        event
    }
}

pub(super) struct TerminalEventData {
    by_turn_id: HashMap<String, Arc<StoredTerminal>>,
    input_turn_ids: HashSet<String>,
    seen_input_owners: HashSet<String>,
    fresh_input_owners: HashSet<String>,
    inputs_trusted: bool,
    source_error: Option<std::io::Error>,
}

impl TerminalEventData {
    pub(super) fn trusted_empty() -> Self {
        Self {
            by_turn_id: HashMap::new(),
            input_turn_ids: HashSet::new(),
            seen_input_owners: HashSet::new(),
            fresh_input_owners: HashSet::new(),
            inputs_trusted: true,
            source_error: None,
        }
    }

    pub(super) fn from_items(items: &[RolloutItem]) -> Self {
        let mut index = Self::trusted_empty();
        index.observe_items(items);
        index
    }

    fn terminal_event(&self, turn_id: &str) -> ThreadStoreResult<Option<Arc<StoredTerminal>>> {
        if let Some(error) = &self.source_error {
            return Err(ThreadStoreError::Internal {
                message: format!("terminal custody is unknown: {error}"),
            });
        }
        Ok(self.by_turn_id.get(turn_id).cloned())
    }

    fn observe_items(&mut self, items: &[RolloutItem]) {
        if let Err(error) = ensure_rollout_source_integrity(items) {
            self.source_error = Some(error);
        }
        for item in items {
            let RolloutItem::EventMsg(event) = item else {
                continue;
            };
            match event {
                EventMsg::TurnStarted(event) => {
                    if self.seen_input_owners.insert(event.turn_id.clone()) && !self.inputs_trusted {
                        self.fresh_input_owners.insert(event.turn_id.clone());
                    }
                }
                EventMsg::ItemCompleted(event)
                    if matches!(&event.item, codex_protocol::items::TurnItem::UserMessage(_)) =>
                {
                    self.seen_input_owners.insert(event.turn_id.clone());
                    if self.inputs_trusted || self.fresh_input_owners.contains(&event.turn_id) {
                        self.input_turn_ids.insert(event.turn_id.clone());
                    }
                }
                EventMsg::ThreadRolledBack(_) => {
                    // A receipt from a removed prefix is not custody evidence.
                    // Leave historical rollback reconstruction to the fallback.
                    self.input_turn_ids.clear();
                    self.fresh_input_owners.clear();
                    self.inputs_trusted = false;
                }
                _ => {}
            }
            let Some(turn_id) = terminal_event_turn_id(event) else {
                continue;
            };
            self.seen_input_owners.insert(turn_id.to_string());
            self.by_turn_id
                .entry(turn_id.to_string())
                .or_insert_with(|| Arc::new(StoredTerminal::new(event)));
        }
    }
}

pub(super) struct TerminalAppendGuard {
    index: Arc<StdMutex<TerminalEventIndex>>,
    data: Option<TerminalEventData>,
    active: bool,
}

impl TerminalAppendGuard {
    pub(super) fn new(index: Arc<StdMutex<TerminalEventIndex>>, items: &[RolloutItem]) -> Self {
        let active = ensure_rollout_source_integrity(items).is_err() || items.iter().any(|item| {
            matches!(item, RolloutItem::EventMsg(event) if terminal_event_turn_id(event).is_some()
                || matches!(event, EventMsg::TurnStarted(_) | EventMsg::ThreadRolledBack(_))
                || matches!(event, EventMsg::ItemCompleted(event) if matches!(&event.item, codex_protocol::items::TurnItem::UserMessage(_))))
        });
        let data = if active {
            let mut terminal_events = index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            terminal_events.pending_terminal_appends += 1;
            terminal_events.revision = terminal_events.revision.wrapping_add(1);
            terminal_events.data.take()
        } else {
            None
        };
        Self {
            index,
            data,
            active,
        }
    }

    pub(super) fn commit(mut self, items: &[RolloutItem]) {
        // The caller holds metadata_sync until settlement, so no other append
        // or recovery can modify the reducer while it is detached.
        if let Some(data) = self.data.as_mut() {
            data.observe_items(items);
        }
        self.settle(true);
    }

    fn settle(&mut self, accepted: bool) {
        if !self.active {
            return;
        }
        let displaced = {
            let mut terminal_events = self
                .index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let displaced = std::mem::replace(&mut terminal_events.data, self.data.take());
            terminal_events.pending_terminal_appends -= 1;
            terminal_events.trusted &= accepted;
            terminal_events.revision = terminal_events.revision.wrapping_add(1);
            displaced
        };
        self.active = false;
        drop(displaced);
    }
}

impl Drop for TerminalAppendGuard {
    fn drop(&mut self) {
        // Cancellation, store errors and unwinding may leave the canonical
        // prefix ambiguous. Restore ownership without restoring trust.
        self.settle(false);
    }
}

fn terminal_event_turn_id(event: &EventMsg) -> Option<&str> {
    match event {
        EventMsg::TurnComplete(event) => Some(event.turn_id.as_str()),
        EventMsg::TurnAborted(event) => event.turn_id.as_deref(),
        _ => None,
    }
}

impl LiveThread {
    /// Proves input custody without materializing history on the trusted live
    /// path. Serialize the stable-storage barrier with canonical appends;
    /// acceptance or process-visible bytes alone cannot transfer input custody.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Binds the input receipt to the synced canonical prefix"
    )]
    pub async fn durable_input_recorded(&self, turn_id: &str) -> ThreadStoreResult<Option<bool>> {
        let mut metadata_sync = self.metadata_sync.lock().await;
        self.thread_store.flush_thread_durable(self.thread_id).await?;
        self.settle_due_metadata_after_barrier(&mut metadata_sync).await?;
        let index = self
            .terminal_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(data) = index.trusted_data() else {
            return Ok(None);
        };
        if data.source_error.is_some() {
            return Ok(None);
        }
        let recorded = data.input_turn_ids.contains(turn_id);
        // An exact new turn witnessed after the last rollback has no
        // ambiguous earlier prefix. Old owners, including late scoped input
        // for a removed turn, must still use rollback-aware reconstruction.
        Ok((data.inputs_trusted || data.fresh_input_owners.contains(turn_id)).then_some(recorded))
    }

    /// A rollback-aware consumer must replay the same stable prefix that the
    /// writer certified, not a later process-visible read after releasing its gate.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Binds replay history to the stable-storage barrier"
    )]
    pub async fn load_durable_input_history(&self) -> ThreadStoreResult<StoredThreadHistory> {
        let mut metadata_sync = self.metadata_sync.lock().await;
        self.thread_store.flush_thread_durable(self.thread_id).await?;
        self.settle_due_metadata_after_barrier(&mut metadata_sync).await?;
        self.load_history(/*include_archived*/ false).await
    }

    /// Returns the first terminal event accepted into the canonical stream for `turn_id`.
    /// An indexed result does not itself establish durability.
    ///
    /// Successful live appends and resume history keep this lookup process-local. A full history
    /// read is reserved for an uncertain append or a known reconstruction gap
    /// that may now be repairable.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serializes canonical history, metadata commits and recovery across asynchronous store operations"
    )]
    pub async fn terminal_event(
        &self,
        turn_id: &str,
        include_archived: bool,
    ) -> ThreadStoreResult<Option<EventMsg>> {
        if let Some(Ok(event)) = self.trusted_terminal_event(turn_id) {
            return Ok(event.as_deref().map(StoredTerminal::event));
        }

        let mut metadata_sync = self.metadata_sync.lock().await;
        if let Some(Ok(event)) = self.trusted_terminal_event(turn_id) {
            // An append or another recovery may have repaired the index while we waited.
            return Ok(event.as_deref().map(StoredTerminal::event));
        }
        // Persist lazy writers on this cold path; a trusted lookup never
        // forces persistence. Successful retirement already flushed the prefix.
        if !self.writer_retired.load(std::sync::atomic::Ordering::Acquire) {
            self.thread_store.persist_thread(self.thread_id).await?;
        }
        self.recover_uncertain_history_after_barrier(
            &mut metadata_sync,
            include_archived,
            /*require_history*/ true,
        )
        .await?;
        let event = self.trusted_terminal_event(turn_id).ok_or_else(|| {
            ThreadStoreError::Internal {
                message: format!("terminal index did not settle for thread {}", self.thread_id),
            }
        })??;
        Ok(event.as_deref().map(StoredTerminal::event))
    }

    fn trusted_terminal_event(
        &self,
        turn_id: &str,
    ) -> Option<ThreadStoreResult<Option<Arc<StoredTerminal>>>> {
        self.terminal_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .trusted_event(turn_id)
    }

    pub(super) fn recover_terminal_index(&self, items: &[RolloutItem]) {
        let revision = {
            let index = self
                .terminal_events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if index.trusted_data().is_some_and(|data| data.source_error.is_none()) {
                return;
            }
            index.revision
        };
        let mut replacement = Some(TerminalEventData::from_items(items));
        {
            let mut index = self
                .terminal_events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if index.revision == revision && index.pending_terminal_appends == 0 {
                std::mem::swap(&mut index.data, &mut replacement);
                index.trusted = true;
            }
        }
        // Construction and destruction of the full reducer stay off the index mutex.
        drop(replacement);
    }
}
