//! A thread's live turn history with its listener binding, settings, state manager.

mod active_stream_replay;
mod applied_config;
mod command_output_replay;
mod listener_command;
mod pending_replies;
mod subscriptions;
mod turn_index;
mod turn_origin;
mod turn_start;

pub(crate) use self::command_output_replay::CommandOutputReplay;
pub(crate) use self::subscriptions::ConnectionCapabilities;
pub(crate) use self::subscriptions::ResumeSubscriptionFence;
pub(crate) use self::subscriptions::SubscriptionKind;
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
use codex_app_server_protocol_types::SortDirection;
use codex_app_server_protocol_projection::IndexedTurnPage;
use codex_app_server_protocol_projection::ThreadHistoryBuilder;
use codex_app_server_protocol_projection::ThreadHistoryChangeSet;
use codex_app_server_protocol_projection::ThreadHistoryItemChange;
use codex_app_server_protocol_projection::clone_turn_with_items_view;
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
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicUsize;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
pub(crate) use listener_command::PendingThreadResumeRequest;
pub(crate) use listener_command::ThreadListenerCommand;
pub(crate) use listener_command::ThreadListenerCommandRoute;
pub(crate) use listener_command::resolve_server_request_on_thread_listener;
pub(crate) use listener_command::thread_listener_command_channel;
pub(crate) use turn_origin::TurnOriginTracker;
use pending_replies::PendingInterrupt;
use pending_replies::PendingRollback;

/// Per-conversation accumulation of the latest states e.g. error message while a turn runs.
#[derive(Default, Clone)]
pub(crate) struct TurnSummary {
    pub(crate) started_at: Option<i64>,
    pub(crate) last_error: Option<TurnError>,
    pub(crate) origin_connection_id: Option<ConnectionId>,
    /// Streams that replaced a subscriber while this turn ran. They are owed
    /// its end and nothing else of the thread.
    pub(crate) end_inheritors: Vec<ConnectionId>,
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
    applied_config: Option<applied_config::AppliedConfig>,
    pub(crate) seen_config_files: Option<crate::external_config_edits::SeenConfigFiles>,
}

impl ThreadState {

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
        self.applied_config = None;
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
        self.turn_index.history.turn(turn_id).map(|turn| clone_turn_with_items_view(turn, TurnItemsView::NotLoaded))
    }

    pub(crate) fn listener_usage(&self) -> Option<(String, codex_protocol::protocol::TokenUsageInfo)> {
        let id = self.listener_usage.as_ref()?;
        self.turn_index.history.turn(id)?;
        Some((id.clone(), self.turn_index.usage.get(id)?.clone()))
    }

    /// A paged rejoin may have no rollout to read. Retain the count per
    /// indexed owner so rollback also exposes the last surviving snapshot.
    pub(crate) fn indexed_usage(&self) -> Option<(String, codex_protocol::protocol::TokenUsageInfo)> {
        self.turn_index.history.turn_order().iter().rev().find_map(|id| {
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
        self.turn_index.initialized || !self.turn_index.history.turn_order().is_empty()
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
        self.install_turn_index(index);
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

    fn install_turn_index(&mut self, mut index: ThreadTurnIndex) {
        self.turn_index_source_partial = false;
        let live_index = std::mem::take(&mut self.turn_index);
        index.usage.extend(live_index.usage);
        index
            .rollback_eligible_turn_ids
            .extend(live_index.rollback_eligible_turn_ids);
        let persisted_len = index.history.turn_order().len();
        let (live_order, mut live_turns) = live_index.history.into_turns();
        let mut overlay = Vec::new();
        for turn_id in &live_order {
            if !index.history.contains_turn(turn_id)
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
            overlay.extend(live_turns.remove(turn_id));
        }
        index.history.overlay_turns(overlay);
        index.overlay_boundaries(live_index.implicit_boundaries, &live_order, persisted_len);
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

    /// Owes `successor` the end of every unfinished turn, or only of those
    /// already owed to `inherited_from`. Returns whether there was one.
    fn inherit_turn_ends(
        &mut self,
        inherited_from: Option<ConnectionId>,
        successor: ConnectionId,
    ) -> bool {
        let current_runs = self.turn_summary_id.is_some() || self.open_turn_id().is_some();
        let mut owed = false;
        for summary in current_runs
            .then_some(&mut self.turn_summary)
            .into_iter()
            .chain(self.pending_turn_summaries.values_mut())
        {
            if inherited_from.is_some_and(|from| !summary.end_inheritors.contains(&from)) {
                continue;
            }
            owed = true;
            if !summary.end_inheritors.contains(&successor) {
                summary.end_inheritors.push(successor);
            }
        }
        owed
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
                self.turn_index.history.turn_order().len(),
                usize::try_from(rollback.num_turns).unwrap_or(usize::MAX),
                |i| self.turn_index.rollback_eligible_turn_ids.contains(&self.turn_index.history.turn_order()[i]),
            );
            let removed_turn_ids = self.turn_index.history.turn_order()[retained..].to_vec();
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
            if !self.turn_index.history.contains_turn(event_turn_id) {
                self.turn_index.implicit_boundaries.record_raw(
                    self.turn_index.history.turn_order().len(), event_turn_id, &payload.item,
                );
            } else if self.current_turn_history.record_raw_user_turn_boundary(event_turn_id, &payload.item) {
                self.turn_index.rollback_eligible_turn_ids.insert(event_turn_id.to_owned());
            }
            return Vec::new();
        }
        let scoped_id = ThreadHistoryBuilder::scoped_event_turn_id(event);
        // An install can reject an implicit owner already finished in the
        // listener's reducer. A later event must not re-index that snapshot.
        if scoped_id.is_some_and(|id| !self.turn_index.history.contains_turn(id)
            && self.turn_index.implicit_boundaries.removed_owner(id))
        {
            return Vec::new();
        }
        let retained_id = scoped_id
            .filter(|id| !self.current_turn_history.contains_turn(id))
            .filter(|id| self.turn_index.history.contains_turn(id));
        let changes = self.current_turn_history.handle_indexed_event_with_changes(
            event,
            retained_id.and_then(|id| self.turn_index.history.turn_mut(id)),
            &mut self.turn_index.implicit_boundaries,
        );
        if let Some(id) = retained_id {
            self.turn_index.history.index_appended_items(id, &changes.changed_items);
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
            self.install_turn_index(index);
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
                .and_then(|turn_id| self.turn_index.history.turn(turn_id))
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
        self.indexed_turns_page(None, limit, direction, items_view).ok().flatten()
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

#[derive(Default)]
struct ThreadStateManagerInner {
    live_connections: HashMap<ConnectionId, ConnectionCapabilities>,
    threads: HashMap<ThreadId, ThreadEntry>,
    thread_ids_by_connection: HashMap<ConnectionId, HashSet<ThreadId>>,
    /// Threads whose running turn's end a connection inherited, so that the
    /// stream that replaces it in turn inherits the same.
    inherited_turn_ends: HashMap<ConnectionId, HashSet<ThreadId>>,
    /// What recently closed connections were subscribed to, for a stream that replaces one of them
    /// but is initialized after it has closed.
    closed_subscriptions: VecDeque<(ConnectionId, HashSet<ThreadId>)>,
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
