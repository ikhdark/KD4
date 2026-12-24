mod active_stream_replay;
mod subscriptions;
mod turn_index;
mod turn_start;

pub(crate) use self::subscriptions::ConnectionCapabilities;
pub(crate) use self::subscriptions::OutOfBandElicitationLeaseKey;
pub(crate) use self::subscriptions::ResumeSubscriptionFence;
pub(crate) use self::turn_index::clone_turn_with_items_view;
pub(crate) use self::turn_start::DirectTurnStartCancellation;
pub(crate) use self::turn_start::DirectTurnStartRegistration;
pub(crate) use self::turn_start::InFlightTaskReference;
pub(crate) use self::turn_start::PendingDirectTurnStart;
pub(crate) use self::turn_start::TurnStartClaim;

use self::subscriptions::ThreadEntry;
use self::turn_index::ThreadTurnIndex;
use self::turn_start::DirectTurnStarts;
use self::turn_start::InFlightTurnRequest;

use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::ConnectionRequestId;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::SortDirection;
use codex_app_server_protocol_projection::ThreadHistoryBuilder;
use codex_app_server_protocol_projection::ThreadHistoryChangeSet;
use codex_app_server_protocol_projection::ThreadHistoryItemChange;
use codex_app_server_protocol_types::ThreadSettings;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnError;
use codex_app_server_protocol_types::TurnItemsView;
use codex_app_server_protocol_types::TurnStatus;
use codex_core::CodexThread;
use codex_protocol::ThreadId;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::Weak;
use std::sync::atomic::AtomicUsize;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

pub(crate) const THREAD_LISTENER_COMMAND_CAPACITY: usize = 256;

#[derive(Default)]
struct TurnOriginState {
    by_turn_id: HashMap<String, ConnectionId>,
}

#[derive(Clone, Default)]
pub(crate) struct TurnOriginTracker {
    state: Arc<StdMutex<TurnOriginState>>,
}

pub(crate) struct TurnOriginReservation {
    tracker: TurnOriginTracker,
    turn_id: String,
    connection_id: ConnectionId,
    committed: bool,
}

impl TurnOriginTracker {
    pub(crate) fn reserve(
        &self,
        turn_id: String,
        connection_id: ConnectionId,
    ) -> TurnOriginReservation {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.by_turn_id.insert(turn_id.clone(), connection_id);
        drop(state);
        TurnOriginReservation {
            tracker: self.clone(),
            turn_id,
            connection_id,
            committed: false,
        }
    }

    fn take(&self, turn_id: &str) -> Option<ConnectionId> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.by_turn_id.remove(turn_id)
    }

    fn remove_if_matches(&self, turn_id: &str, connection_id: ConnectionId) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.by_turn_id.get(turn_id) == Some(&connection_id) {
            state.by_turn_id.remove(turn_id);
        }
    }
}

impl TurnOriginReservation {
    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for TurnOriginReservation {
    fn drop(&mut self) {
        if !self.committed {
            self.tracker
                .remove_if_matches(&self.turn_id, self.connection_id);
        }
    }
}

pub(crate) struct PendingThreadResumeRequest {
    pub(crate) request_id: ConnectionRequestId,
    pub(crate) history_items: Option<Vec<RolloutItem>>,
    pub(crate) history_generation: u64,
    pub(crate) listener_generation: u64,
    pub(crate) dynamic_tool_executor: bool,
    pub(crate) thread_summary: codex_app_server_protocol_types::Thread,
    pub(crate) include_turns: bool,
    pub(crate) initial_turns_page:
        Option<codex_app_server_protocol_types::ThreadResumeInitialTurnsPageParams>,
}

// ThreadListenerCommand is used to perform operations in the context of the thread listener, for serialization purposes.
pub(crate) enum ThreadListenerCommand {
    // SendThreadResumeResponse is used to resume an already running thread by sending the thread's history to the client and atomically subscribing for new updates.
    SendThreadResumeResponse(Box<PendingThreadResumeRequest>),
    // ResolveServerRequest is used to notify the client that the request has been resolved.
    // It is executed in the thread listener's context to ensure that the resolved notification is ordered with regard to the request itself.
    ResolveServerRequest {
        request_id: RequestId,
        completion_tx: oneshot::Sender<()>,
    },
}

pub(crate) type ThreadListenerCommandRoute =
    (mpsc::Sender<ThreadListenerCommand>, CancellationToken);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ResolveServerRequestFailure {
    ListenerNotRunning,
    ListenerClosed,
    CompletionDropped,
    DeliveryTimedOut,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ResolveServerRequestError {
    pub(crate) request_id: RequestId,
    pub(crate) failure: ResolveServerRequestFailure,
}

pub(crate) fn thread_listener_command_channel() -> (
    mpsc::Sender<ThreadListenerCommand>,
    mpsc::Receiver<ThreadListenerCommand>,
) {
    mpsc::channel(THREAD_LISTENER_COMMAND_CAPACITY)
}

/// Per-conversation accumulation of the latest states e.g. error message while a turn runs.
#[derive(Default, Clone)]
pub(crate) struct TurnSummary {
    pub(crate) started_at: Option<i64>,
    pub(crate) last_error: Option<TurnError>,
    pub(crate) origin_connection_id: Option<ConnectionId>,
}

#[derive(Debug)]
pub(crate) struct IndexedTurnPage {
    pub(crate) turns: Vec<Turn>,
    pub(crate) more_turns_available: bool,
}

#[derive(Debug)]
pub(crate) struct IndexedItemPage {
    pub(crate) items: Vec<IndexedThreadItem>,
    pub(crate) more_items_available: bool,
}

#[derive(Debug)]
pub(crate) struct IndexedThreadItem {
    pub(crate) turn_id: String,
    pub(crate) item: codex_app_server_protocol_types::ThreadItem,
}

struct PendingInterrupt {
    request_id: ConnectionRequestId,
    turn_id: String,
    cancelled: tokio_util::sync::CancellationToken,
}

struct PendingRollback {
    request_id: ConnectionRequestId,
    cancelled: tokio_util::sync::CancellationToken,
}

pub(crate) struct PreparedTurnIndex(ThreadTurnIndex);

pub(crate) struct PreparedResumeHistory {
    turn_index: Option<ThreadTurnIndex>,
    current_turn_history: Option<ThreadHistoryBuilder>,
}

#[derive(Default)]
pub(crate) struct ThreadState {
    pending_interrupts: Vec<PendingInterrupt>,
    pending_rollbacks: Option<PendingRollback>,
    pub(crate) turn_summary: TurnSummary,
    turn_summary_id: Option<String>,
    // Core can publish an old terminal after its successor has started. Retain
    // only that unfinished turn's metadata, never a second copy of its items.
    pending_turn_summaries: HashMap<String, TurnSummary>,
    pub(crate) listener_cancellation: Option<CancellationToken>,
    pub(crate) experimental_raw_events: bool,
    pub(crate) listener_generation: u64,
    resume_history_seeded_generation: Option<u64>,
    last_thread_settings: Option<ThreadSettings>,
    // Core's unique submission ID indexes the requesting connection and client correlation ID.
    pending_thread_settings_updates: HashMap<String, (ConnectionId, String)>,
    listener_command_tx: Option<mpsc::Sender<ThreadListenerCommand>>,
    current_turn_history: ThreadHistoryBuilder,
    active_stream_replay: active_stream_replay::ActiveStreamReplay,
    listener_usage: Option<String>,
    turn_index: ThreadTurnIndex,
    turn_index_source_partial: bool,
    turn_index_rollback_generation: u64,
    turn_origin_tracker: TurnOriginTracker,
    listener_thread: Option<Weak<CodexThread>>,
}

impl ThreadState {
    pub(crate) fn reserve_interrupt(
        &mut self,
        request_id: ConnectionRequestId,
        turn_id: String,
    ) -> tokio_util::sync::DropGuard {
        // A dropped request invalidates its entry synchronously, even while the
        // async ThreadState mutex is held elsewhere. Prune those tombstones on
        // each admission; terminal draining also removes and filters them.
        self.pending_interrupts
            .retain(|pending| !pending.cancelled.is_cancelled());
        let cancelled = tokio_util::sync::CancellationToken::new();
        let guard = cancelled.clone().drop_guard();
        self.pending_interrupts.push(PendingInterrupt {
            request_id,
            turn_id,
            cancelled,
        });
        guard
    }

    pub(crate) fn take_pending_interrupts(&mut self, turn_id: &str) -> Vec<ConnectionRequestId> {
        let mut requests = Vec::new();
        self.pending_interrupts.retain(|pending| {
            if pending.cancelled.is_cancelled() {
                return false;
            }
            if pending.turn_id == turn_id {
                requests.push(pending.request_id.clone());
                return false;
            }
            true
        });
        requests
    }

    /// Claim a response when core settled without an abort event (or before its delivery).
    pub(crate) fn finish_interrupt(&mut self, request_id: &ConnectionRequestId) -> bool {
        let mut pending_response = false;
        self.pending_interrupts.retain(|pending| {
            if &pending.request_id == request_id {
                pending_response = !pending.cancelled.is_cancelled();
                return false;
            }
            true
        });
        pending_response
    }


    pub(crate) fn reserve_rollback(
        &mut self,
        request_id: ConnectionRequestId,
    ) -> Option<tokio_util::sync::DropGuard> {
        if self.has_pending_rollback() {
            return None;
        }
        let cancelled = tokio_util::sync::CancellationToken::new();
        let guard = cancelled.clone().drop_guard();
        self.pending_rollbacks = Some(PendingRollback {
            request_id,
            cancelled,
        });
        Some(guard)
    }

    pub(crate) fn has_pending_rollback(&self) -> bool {
        self.pending_rollbacks
            .as_ref()
            .is_some_and(|pending| !pending.cancelled.is_cancelled())
    }

    pub(crate) fn take_pending_rollback(&mut self) -> Option<ConnectionRequestId> {
        self.pending_rollbacks
            .take()
            .filter(|pending| !pending.cancelled.is_cancelled())
            .map(|pending| pending.request_id)
    }

    pub(crate) fn listener_matches(&self, conversation: &Arc<CodexThread>) -> bool {
        self.listener_thread
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|existing| Arc::ptr_eq(&existing, conversation))
    }

    pub(crate) fn set_listener(
        &mut self,
        cancellation: CancellationToken,
        conversation: &Arc<CodexThread>,
        thread_settings_baseline: ThreadSettings,
    ) -> (mpsc::Receiver<ThreadListenerCommand>, u64) {
        if let Some(previous) = self.listener_cancellation.replace(cancellation) {
            previous.cancel();
        }
        self.active_stream_replay = active_stream_replay::ActiveStreamReplay::default();
        self.listener_usage = None;
        self.listener_generation = self.listener_generation.wrapping_add(1);
        self.last_thread_settings = Some(thread_settings_baseline);
        self.pending_thread_settings_updates.clear();
        let (listener_command_tx, listener_command_rx) = thread_listener_command_channel();
        self.listener_command_tx = Some(listener_command_tx);
        self.listener_thread = Some(Arc::downgrade(conversation));
        (listener_command_rx, self.listener_generation)
    }

    pub(crate) fn clear_listener(&mut self) {
        if let Some(cancellation) = self.listener_cancellation.take() {
            cancellation.cancel();
        }
        self.listener_command_tx = None;
        self.pending_thread_settings_updates.clear();
        self.active_stream_replay = active_stream_replay::ActiveStreamReplay::default();
        self.listener_usage = None;
        self.current_turn_history.reset();
        self.turn_summary = TurnSummary::default();
        self.turn_summary_id = None;
        self.pending_turn_summaries.clear();
        self.listener_thread = None;
    }

    pub(crate) fn listener_command_tx(&self) -> Option<mpsc::Sender<ThreadListenerCommand>> {
        self.listener_command_tx.clone()
    }

    pub(crate) fn listener_command_route(&self) -> Option<ThreadListenerCommandRoute> {
        self.listener_command_tx
            .clone()
            .zip(self.listener_cancellation.clone())
    }

    pub(crate) fn resume_history_is_seeded_for_current_listener(&self) -> bool {
        self.listener_command_tx.is_some()
            && self.resume_history_seeded_generation == Some(self.listener_generation)
    }

    pub(crate) fn active_turn_snapshot(&self) -> Option<Turn> {
        self.current_turn_history.active_turn_snapshot()
    }

    pub(crate) fn indexed_turn_snapshot(&self, turn_id: &str) -> Option<Turn> {
        self.turn_index.turns.get(turn_id).map(|turn| clone_turn_with_items_view(turn, TurnItemsView::NotLoaded))
    }

    pub(crate) fn listener_usage(&self) -> Option<(String, codex_protocol::protocol::TokenUsageInfo)> {
        let id = self.listener_usage.as_ref()?;
        self.turn_index.turns.get(id)?;
        Some((id.clone(), self.turn_index.usage.get(id)?.clone()))
    }

    /// A paged rejoin may have no rollout to read. Retain the count per
    /// indexed owner so rollback also exposes the last surviving snapshot.
    pub(crate) fn indexed_usage(&self) -> Option<(String, codex_protocol::protocol::TokenUsageInfo)> {
        self.turn_index.order.iter().rev().find_map(|id| {
            self.turn_index.usage.get(id).map(|info| (id.clone(), info.clone()))
        })
    }

    pub(crate) fn note_turn_snapshot(&mut self, notification: &codex_app_server_protocol_types::ServerNotification) {
        self.active_stream_replay.note_turn_snapshot(notification);
    }

    pub(crate) fn active_stream_replay(
        &self,
    ) -> Vec<codex_app_server_protocol_types::ServerNotification> {
        self.active_stream_replay.snapshot(self.in_progress_turn_id())
    }

    pub(crate) fn owns_live_history(&self, thread: &Arc<CodexThread>) -> bool {
        self.listener_matches(thread) && self.listener_active()
    }

    pub(crate) fn listener_active(&self) -> bool {
        self.listener_command_tx.as_ref().is_some_and(|tx| !tx.is_closed())
            && self.listener_cancellation.as_ref().is_some_and(|token| !token.is_cancelled())
    }

    // A background command can finish after the turn's durable barrier.
    // Its completion is authoritative even while the thread is idle.
    pub(crate) fn has_indexed_history(&self) -> bool {
        self.turn_index.initialized || !self.turn_index.order.is_empty()
    }

    pub(crate) fn has_live_in_progress_turn(&self) -> bool {
        self.active_stream_replay.is_active_turn(self.in_progress_turn_id())
    }

    pub(crate) fn active_turn_id(&self) -> Option<&str> {
        self.current_turn_history.active_turn_id()
    }

    pub(crate) fn turn_index_history_generation(&self) -> u64 {
        self.turn_index_rollback_generation
    }

    /// Whether history read at `expected_generation` may seed the index. Core
    /// commits a rollback marker to the rollout before this listener consumes
    /// its live ThreadRolledBack, so a read during a pending rollback may
    /// already reflect it and the live event would remove those turns again.
    pub(crate) fn history_seed_is_current(&self, expected_generation: u64) -> bool {
        self.turn_index_rollback_generation == expected_generation && !self.has_pending_rollback()
    }

    /// Project durable items without holding the live state lock.
    pub(crate) fn prepare_turn_index(
        items: &[RolloutItem],
    ) -> std::io::Result<PreparedTurnIndex> {
        codex_rollout::ensure_rollout_source_integrity(items)?;
        let (index, _) = Self::project_turn_index(items)?;
        Ok(PreparedTurnIndex(index))
    }

    /// Commit only if no rollback invalidated the snapshot. A reader that lost
    /// the race to another initializer must leave that live index intact.
    pub(crate) fn try_seed_prepared_turn_index(
        &mut self,
        prepared: std::io::Result<PreparedTurnIndex>,
        expected_generation: u64,
    ) -> Result<(), ()> {
        if self.turn_index.initialized && !self.turn_index_source_partial {
            return Ok(());
        }
        let Ok(PreparedTurnIndex(index)) = prepared else {
            if self.turn_index_rollback_generation == expected_generation {
                self.turn_index_source_partial = true;
            }
            return Err(());
        };
        if !self.history_seed_is_current(expected_generation) {
            return Err(());
        }
        self.install_turn_index(index, false);
        Ok(())
    }

    fn project_turn_index(items: &[RolloutItem]) -> std::io::Result<(ThreadTurnIndex, ThreadHistoryBuilder)> {
        let mut index = ThreadTurnIndex::default();
        let mut builder = ThreadHistoryBuilder::new();
        for item in items {
            if let RolloutItem::EventMsg(EventMsg::TokenCount(count)) = item
                && let Some(info) = &count.info
                && let Some(id) = builder.active_turn_id()
            {
                index.usage.insert(id.to_owned(), info.clone());
            }
            let changes = builder.handle_rollout_item_with_changes(item);
            builder.ensure_unambiguous_turn_ids()?;
            for turn_id in changes
                .changed_turns
                .iter()
                .map(|change| &change.turn_id)
                .chain(changes.changed_items.iter().map(|change| &change.turn_id))
            {
                if builder.is_rollback_eligible_turn(turn_id) {
                    index.rollback_eligible_turn_ids.insert(turn_id.clone());
                }
            }
            index.apply_changes(changes);
        }
        index.implicit_boundaries = builder.take_implicit_rollback_boundaries();
        Ok((index, builder))
    }

    fn install_turn_index(&mut self, mut index: ThreadTurnIndex, source_partial: bool) {
        self.turn_index_source_partial = source_partial;
        let mut live_index = std::mem::take(&mut self.turn_index);
        index.usage.extend(live_index.usage);
        index
            .rollback_eligible_turn_ids
            .extend(live_index.rollback_eligible_turn_ids);
        let persisted_len = index.order.len();
        if !live_index.order.is_empty() {
            for turn_id in &live_index.order {
                if !index.turns.contains_key(turn_id)
                    && index.implicit_boundaries.rejects_overlay(turn_id, &live_index.implicit_boundaries)
                {
                    index.implicit_boundaries.remove_owner(turn_id);
                    index.rollback_eligible_turn_ids.remove(turn_id);
                    index.usage.remove(turn_id);
                    if self.current_turn_history.active_turn_id() == Some(turn_id.as_str()) {
                        self.current_turn_history.reset();
                    }
                    continue;
                }
                if let Some(turn) = live_index.turns.remove(turn_id) {
                    index.overlay_turn(turn);
                }
            }
            index.rebuild_positions();
        }
        index.overlay_boundaries(live_index.implicit_boundaries, &live_index.order, persisted_len);
        index.initialized = true;
        self.turn_index = index;
    }

    pub(crate) fn in_progress_turn_id(&self) -> Option<&str> {
        self.current_turn_history.in_progress_turn_id()
    }

    pub(crate) fn open_turn_id(&self) -> Option<&str> {
        self.current_turn_history
            .has_active_turn()
            .then(|| self.current_turn_history.active_turn_id())
            .flatten()
    }

    pub(crate) fn is_current_summary_turn(&self, turn_id: &str) -> bool {
        self.turn_summary_id
            .as_deref()
            .or_else(|| self.in_progress_turn_id())
            .map_or(
                !self.pending_turn_summaries.contains_key(turn_id),
                |current| current == turn_id,
            )
    }

    pub(crate) fn turn_summary_for(&self, turn_id: &str) -> Option<&TurnSummary> {
        if self.is_current_summary_turn(turn_id) {
            Some(&self.turn_summary)
        } else {
            self.pending_turn_summaries.get(turn_id)
        }
    }

    pub(crate) fn turn_summary_for_mut(&mut self, turn_id: &str) -> Option<&mut TurnSummary> {
        if self.is_current_summary_turn(turn_id) {
            Some(&mut self.turn_summary)
        } else {
            self.pending_turn_summaries.get_mut(turn_id)
        }
    }

    pub(crate) fn take_turn_summary(&mut self, turn_id: &str) -> TurnSummary {
        if let Some(summary) = self.pending_turn_summaries.remove(turn_id) {
            summary
        } else if self.is_current_summary_turn(turn_id) {
            self.turn_summary_id = None;
            std::mem::take(&mut self.turn_summary)
        } else {
            TurnSummary::default()
        }
    }


    pub(crate) fn track_current_turn_event_with_reconciled_wait_items(
        &mut self,
        thread_id: ThreadId,
        event_turn_id: &str,
        event: &EventMsg,
    ) -> Vec<ThreadHistoryItemChange> {
        // Live errors carry the originating submission on the Event envelope.
        // A rejected settings update, for example, belongs to its own ID.
        // Do not let the unscoped history reducer
        // attach that error to a different active turn.
        if matches!(event, EventMsg::Error(_))
            && !event_turn_id.is_empty()
            && self
                .current_turn_history
                .active_turn_id_if_explicit()
                .is_some_and(|turn_id| turn_id != event_turn_id)
        {
            return Vec::new();
        }
        let review_event = match event {
            EventMsg::ItemStarted(payload) => matches!(&payload.item,
                codex_protocol::items::TurnItem::EnteredReviewMode(_) | codex_protocol::items::TurnItem::ExitedReviewMode(_)),
            EventMsg::ItemCompleted(payload) => matches!(&payload.item,
                codex_protocol::items::TurnItem::EnteredReviewMode(_) | codex_protocol::items::TurnItem::ExitedReviewMode(_)),
            _ => false,
        };
        if review_event
            && let Some(owner) = ThreadHistoryBuilder::scoped_event_turn_id(event)
            && !self.current_turn_history.contains_turn(owner)
            && !self.turn_index.turns.contains_key(owner)
        {
            // Live history owns all valid explicit turns in this index. An
            // idle reducer reset must not revive a removed review owner.
            return Vec::new();
        }
        self.active_stream_replay.track(thread_id, event_turn_id, event);
        if let EventMsg::TokenCount(count) = event
            && let Some(info) = &count.info
        {
            // The event envelope still has the exact owner; a stored count
            // alone can only infer it from neighboring rollout records.
            self.turn_index.usage.insert(event_turn_id.to_owned(), info.clone());
            self.listener_usage = Some(event_turn_id.to_owned());
        }
        if let EventMsg::TurnStarted(payload) = event {
            if self.turn_summary_id.as_deref() != Some(event_turn_id) {
                let previous = std::mem::take(&mut self.turn_summary);
                if let Some(previous_id) = self.turn_summary_id.replace(event_turn_id.to_string()) {
                    self.pending_turn_summaries.insert(previous_id, previous);
                }
            }
            self.turn_summary.started_at = payload.started_at;
            self.turn_summary.origin_connection_id = self.turn_origin_tracker.take(event_turn_id);
        }
        if let EventMsg::ThreadRolledBack(rollback) = event {
            self.listener_usage = None;
            self.turn_index_rollback_generation =
                self.turn_index_rollback_generation.wrapping_add(1);
            // The current-turn reducer is reset at terminal boundaries. Only
            // the pagination index retains the complete ordered live history.
            let retained = self.turn_index.implicit_boundaries.retained_len(
                self.turn_index.order.len(),
                usize::try_from(rollback.num_turns).unwrap_or(usize::MAX),
                |i| self.turn_index.rollback_eligible_turn_ids.contains(&self.turn_index.order[i]),
            );
            let removed_turn_ids = self.turn_index.order[retained..].to_vec();
            for turn_id in &removed_turn_ids {
                self.pending_turn_summaries.remove(turn_id);
                if self.turn_summary_id.as_ref() == Some(turn_id) {
                    self.turn_summary_id = None;
                    self.turn_summary = TurnSummary::default();
                }
            }
            if rollback.num_turns > 0 {
                // The index already applied the cut. A partial reducer must
                // not independently walk a different visible suffix.
                self.current_turn_history.reset();
            }
            self.turn_index.apply_changes(ThreadHistoryChangeSet {
                removed_turn_ids,
                ..Default::default()
            });
            return Vec::new();
        }
        if let EventMsg::RawResponseItem(payload) = event {
            // Every listener requests these events, including trusted mailbox
            // inputs that have no visible UserMessage. Do not expose raw bytes
            // or resurrect a removed turn just to retain rollback provenance.
            if !self.turn_index.turns.contains_key(event_turn_id) {
                self.turn_index.implicit_boundaries.record_raw(
                    self.turn_index.order.len(), event_turn_id, &payload.item,
                );
            } else if self.current_turn_history.record_raw_user_turn_boundary(event_turn_id, &payload.item) {
                self.turn_index.rollback_eligible_turn_ids.insert(event_turn_id.to_owned());
            }
            return Vec::new();
        }
        let scoped_id = ThreadHistoryBuilder::scoped_event_turn_id(event);
        // An install can reject an implicit owner already finished in the
        // listener's reducer. A later event must not re-index that snapshot.
        if scoped_id.is_some_and(|id| !self.turn_index.turns.contains_key(id)
            && self.turn_index.implicit_boundaries.removed_owner(id))
        {
            return Vec::new();
        }
        let retained_id = scoped_id
            .filter(|id| !self.current_turn_history.contains_turn(id))
            .filter(|id| self.turn_index.turns.contains_key(*id));
        let changes = self.current_turn_history.handle_indexed_event_with_changes(
            event,
            retained_id.and_then(|id| self.turn_index.turns.get_mut(id)),
            &mut self.turn_index.implicit_boundaries,
        );
        if let Some(id) = retained_id {
            self.turn_index.index_retained_turn_changes(id, &changes);
        }
        // Ordinary item events already emit their own notifications. Only abort
        // reconciliation creates terminal items that have no core ItemCompleted.
        let reconciled_wait_items = if matches!(event, EventMsg::TurnAborted(_)) {
            changes
                .changed_items
                .iter()
                .filter(|change| {
                    matches!(
                        change.item,
                        codex_app_server_protocol_types::ThreadItem::CollabAgentToolCall {
                            tool: codex_app_server_protocol_types::CollabAgentTool::Wait,
                            status: codex_app_server_protocol_types::CollabAgentToolCallStatus::Failed,
                            ..
                        }
                    )
                })
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        for turn_id in changes
            .changed_turns
            .iter()
            .map(|change| &change.turn_id)
            .chain(changes.changed_items.iter().map(|change| &change.turn_id))
        {
            if self.current_turn_history.is_rollback_eligible_turn(turn_id) {
                self.turn_index
                    .rollback_eligible_turn_ids
                    .insert(turn_id.clone());
            }
        }
        if retained_id.is_none() {
            self.turn_index.apply_changes(changes);
        }
        if matches!(event, EventMsg::TurnAborted(_) | EventMsg::TurnComplete(_))
            && !self.current_turn_history.has_active_turn()
        {
            self.current_turn_history.reset();
        }
        reconciled_wait_items
    }

    pub(crate) fn resume_history_preparation_needs(&self) -> (bool, bool) {
        (
            !self.turn_index.initialized || self.turn_index_source_partial,
            self.current_turn_history.in_progress_turn_id().is_none(),
        )
    }

    pub(crate) fn prepare_resume_history(
        items: &[RolloutItem],
        needs_index: bool,
        needs_current_history: bool,
    ) -> std::io::Result<PreparedResumeHistory> {
        codex_rollout::ensure_rollout_source_integrity(items)?;
        let (turn_index, current_turn_history) = if needs_index {
            // The index collects change sets from the same builder that
            // tracks the listener's active turn. Reuse that replay.
            let (index, history) = Self::project_turn_index(items)?;
            // Installing the index can retire the live implicit turn. Keep
            // the projected fallback until the listener chooses its history.
            (Some(index), Some(history))
        } else {
            let history = needs_current_history.then(|| {
                let mut history = ThreadHistoryBuilder::new();
                for item in items {
                    history.handle_rollout_item(item);
                }
                history.ensure_unambiguous_turn_ids()?;
                Ok::<_, std::io::Error>(history)
            }).transpose()?;
            (None, history)
        };
        Ok(PreparedResumeHistory { turn_index, current_turn_history })
    }

    pub(crate) fn seed_resume_history_for_listener(
        &mut self,
        prepared: PreparedResumeHistory,
        listener_generation: u64,
        history_generation: u64,
    ) -> bool {
        if self.listener_generation != listener_generation || self.listener_command_tx.is_none() {
            return false;
        }
        // Prepared current-turn history can be stale even if another reader
        // already initialized the index. Fence both consumers of the snapshot.
        if !self.history_seed_is_current(history_generation) {
            return false;
        }
        if !self.turn_index.initialized || self.turn_index_source_partial {
            let Some(index) = prepared.turn_index else {
                return false;
            };
            self.install_turn_index(index, false);
        }
        // Persisted history can lag events already consumed by this listener.
        // Keep the live turn, including its pending approvals, when rejoining it.
        if self.current_turn_history.in_progress_turn_id().is_none() {
            let Some(history) = prepared.current_turn_history else {
                return false;
            };
            self.current_turn_history = history;
            // A lagging resume snapshot must not resurrect a turn whose terminal
            // event this listener has already consumed and indexed.
            if self
                .current_turn_history
                .in_progress_turn_id()
                .and_then(|turn_id| self.turn_index.turns.get(turn_id))
                .is_some_and(|turn| turn.status != TurnStatus::InProgress)
            {
                self.current_turn_history.reset();
            }
        }
        self.resume_history_seeded_generation = Some(listener_generation);
        true
    }

    /// The listener's index overlays every completion consumed since the durable
    /// snapshot. Capture this before admitting the observer, not in the RPC task.
    pub(crate) fn resume_turns_snapshot(
        &self,
        limit: usize,
        direction: SortDirection,
        items_view: TurnItemsView,
    ) -> Option<IndexedTurnPage> {
        if self.turn_index_source_partial {
            return None;
        }
        self.turn_index.page(None, limit, direction, items_view).ok().flatten()
    }

    pub(crate) fn turn_origin_tracker(&self) -> TurnOriginTracker {
        self.turn_origin_tracker.clone()
    }

    pub(crate) fn reserve_thread_settings_update(
        &mut self,
        submission_id: String,
        connection_id: ConnectionId,
        update_id: String,
    ) -> Result<(), &'static str> {
        const MAX_PENDING_UPDATES: usize = 128;
        if self.pending_thread_settings_updates.len() >= MAX_PENDING_UPDATES {
            return Err("too many pending thread settings updates");
        }
        if self
            .pending_thread_settings_updates
            .values()
            .any(|(owner, pending_id)| *owner == connection_id && pending_id == &update_id)
        {
            return Err("updateId already identifies a pending thread settings update");
        }
        self.pending_thread_settings_updates
            .insert(submission_id, (connection_id, update_id));
        Ok(())
    }

    pub(crate) fn take_thread_settings_update(
        &mut self,
        submission_id: &str,
    ) -> Option<(ConnectionId, String)> {
        self.pending_thread_settings_updates.remove(submission_id)
    }

    pub(crate) fn note_thread_settings(&mut self, thread_settings: ThreadSettings) -> bool {
        let changed = self.last_thread_settings.as_ref() != Some(&thread_settings);
        self.last_thread_settings = Some(thread_settings);
        changed
    }
}

pub(crate) async fn resolve_server_request_on_thread_listener(
    thread_state: &Arc<Mutex<ThreadState>>,
    request_id: RequestId,
) -> Result<(), ResolveServerRequestError> {
    fn unresolved(
        request_id: RequestId,
        failure: ResolveServerRequestFailure,
    ) -> ResolveServerRequestError {
        ResolveServerRequestError {
            request_id,
            failure,
        }
    }

    let (completion_tx, completion_rx) = oneshot::channel();
    let listener_command_tx = {
        let state = thread_state.lock().await;
        state.listener_command_route()
    };
    let Some((listener_command_tx, cancellation)) = listener_command_tx else {
        return Err(unresolved(
            request_id,
            ResolveServerRequestFailure::ListenerNotRunning,
        ));
    };

    let unresolved_request_id = request_id.clone();
    let deadline = tokio::time::Instant::now() + crate::outgoing_message::RESOURCE_DELIVERY_TIMEOUT;
    let sent = tokio::select! {
        biased;
        _ = cancellation.cancelled() => false,
        _ = tokio::time::sleep_until(deadline) => {
            return Err(unresolved(unresolved_request_id, ResolveServerRequestFailure::DeliveryTimedOut));
        }
        result = listener_command_tx.send(ThreadListenerCommand::ResolveServerRequest {
            request_id,
            completion_tx,
        }) => result.is_ok(),
    };
    if !sent {
        return Err(unresolved(
            unresolved_request_id,
            ResolveServerRequestFailure::ListenerClosed,
        ));
    }

    let completed = tokio::select! {
        biased;
        _ = cancellation.cancelled() => false,
        _ = tokio::time::sleep_until(deadline) => {
            return Err(unresolved(unresolved_request_id, ResolveServerRequestFailure::DeliveryTimedOut));
        }
        result = completion_rx => result.is_ok(),
    };
    if !completed {
        return Err(unresolved(
            unresolved_request_id,
            ResolveServerRequestFailure::CompletionDropped,
        ));
    }
    Ok(())
}



#[derive(Default)]
struct ThreadStateManagerInner {
    live_connections: HashMap<ConnectionId, ConnectionCapabilities>,
    threads: HashMap<ThreadId, ThreadEntry>,
    thread_ids_by_connection: HashMap<ConnectionId, HashSet<ThreadId>>,
    out_of_band_elicitation_leases:
        HashMap<ThreadId, HashMap<OutOfBandElicitationLeaseKey, Weak<CodexThread>>>,
    in_flight_tasks: HashMap<String, InFlightTaskReference>,
    in_flight_turn_starts: HashMap<ThreadId, String>,
    in_flight_client_submissions: HashMap<ThreadId, (String, String, String)>,
    in_flight_turn_requests: HashMap<ThreadId, InFlightTurnRequest>,
    turn_start_cancellation: HashMap<ThreadId, tokio_util::sync::CancellationToken>,
}

#[derive(Clone, Default)]
pub(crate) struct ThreadStateManager {
    state: Arc<Mutex<ThreadStateManagerInner>>,
    // Entries are additionally bounded by existing admitted RPC work budgets.
    direct_turn_starts: DirectTurnStarts,
    /// Live connections that can generate attestation, readable without the async state lock.
    attestation_capable_connections: Arc<AtomicUsize>,
}

impl ThreadStateManager {
    pub(crate) fn new() -> Self {
        Self::default()
    }
}
