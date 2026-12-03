//! Replays persisted token usage snapshots when a client attaches to an existing thread.
//!
//! The message processor decides when replay is allowed and preserves JSON-RPC response
//! ordering. This module owns notification construction and the attribution rules that
//! map the latest persisted `TokenCount` back to a v2 turn id.
//!
//! Rollout histories can contain explicit turn ids or generated turn ids. When explicit
//! ids do not match the rebuilt thread, replay falls back to the active turn position at
//! the time the `TokenCount` was persisted so the notification still targets the
//! corresponding rebuilt turn.

use std::sync::Arc;

use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_projection::ThreadHistoryBuilder;
use codex_app_server_protocol_types::ThreadTokenUsage;
use codex_app_server_protocol_types::ThreadTokenUsageUpdatedNotification;
use codex_app_server_protocol_types::Turn;
use codex_protocol::ThreadId;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::TokenUsageInfo;
use codex_rollout::is_persisted_rollout_item;

use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::OutgoingMessageSender;

/// Sends a restored token usage update to the connection that attached to a thread.
///
/// This is lifecycle replay rather than a model event: the rollout already contains
/// the original `TokenCount`, and emitting through `send_event` here would duplicate
/// persisted usage records. Keeping replay connection-scoped also avoids
/// surprising other subscribers with a historical usage update while they may be
/// rendering live turn events.
pub(super) async fn send_thread_token_usage_update_to_connection(
    outgoing: &Arc<OutgoingMessageSender>,
    connection_id: ConnectionId,
    thread_id: ThreadId,
    replay: TokenUsageReplaySnapshot,
) {
    let notification = ThreadTokenUsageUpdatedNotification {
        thread_id: thread_id.to_string(),
        turn_id: replay.turn_id,
        token_usage: ThreadTokenUsage::from(replay.info),
    };
    outgoing
        .send_initial_component_notification_to_connection(
            connection_id,
            ServerNotification::ThreadTokenUsageUpdated(notification),
        )
        .await;
}

/// Identifies the turn that was active when a `TokenCount` record appeared.
///
/// The id is preferred when it still appears in the rebuilt thread. The position is a
/// fallback for histories whose implicit turn ids are regenerated during reconstruction.
#[derive(PartialEq, Eq)]
struct TokenUsageTurnOwner {
    id: String,
    position: Option<usize>,
}

pub(super) struct TokenUsageReplaySnapshot {
    pub(super) turn_id: String,
    pub(super) info: TokenUsageInfo,
}

#[derive(Default)]
pub(super) struct TokenUsageReplay {
    // Keep one latest historical snapshot per retained turn. Rollback can
    // remove the newest turn without erasing an earlier surviving snapshot.
    snapshots: Vec<(Option<TokenUsageTurnOwner>, TokenUsageInfo)>,
}

impl TokenUsageReplay {
    fn observe_rollout_item(&mut self, builder: &ThreadHistoryBuilder, item: &RolloutItem) {
        if let RolloutItem::EventMsg(EventMsg::TokenCount(event)) = item
            && let Some(info) = &event.info
        {
            let owner = builder.active_turn_id().map(|id| TokenUsageTurnOwner {
                id: id.to_string(),
                position: builder.active_turn_position(),
            });
            if let Some((previous, value)) = self.snapshots.last_mut()
                && previous == &owner
            {
                *value = info.clone();
            } else {
                self.snapshots.push((owner, info.clone()));
            }
        }
    }

    fn prune_rolled_back_owners(&mut self, builder: &ThreadHistoryBuilder) {
        let last = builder.active_turn_position();
        self.snapshots.retain(|(owner, _)| {
            owner.as_ref().is_some_and(|owner| {
                owner.position.is_some_and(|position| last.is_some_and(|last| position <= last))
            })
        });
    }

    pub(super) fn into_snapshot(self, turns: &[Turn]) -> Option<TokenUsageReplaySnapshot> {
        let (owner, info) = self.snapshots.into_iter().last()?;
        Some(TokenUsageReplaySnapshot {
            turn_id: owner?.resolve(turns)?,
            info,
        })
    }
}

impl TokenUsageTurnOwner {
    fn resolve(self, turns: &[Turn]) -> Option<String> {
        let positional_turn = self.position.and_then(|position| turns.get(position));
        if positional_turn.is_some_and(|turn| turn.id == self.id) {
            return Some(self.id);
        }
        if turns.iter().any(|turn| turn.id == self.id) {
            return Some(self.id);
        }
        positional_turn.map(|turn| turn.id.clone())
    }
}

pub(super) fn snapshot_from_history(
    rollout_items: &[RolloutItem],
    active_turn: Option<&Turn>,
) -> Option<TokenUsageReplaySnapshot> {
    let mut replay = TokenUsageReplay::default();
    let mut turns = codex_app_server_protocol_projection::build_turns_from_rollout_items_with_observer(
        rollout_items.iter().filter(|item| is_persisted_rollout_item(item, ThreadHistoryMode::Legacy)),
        codex_app_server_protocol_types::TurnItemsView::NotLoaded,
        |builder, item, applied| {
            if !applied {
                replay.observe_rollout_item(builder, item);
            } else if matches!(item, RolloutItem::EventMsg(EventMsg::ThreadRolledBack(_))) {
                replay.prune_rolled_back_owners(builder);
            }
        },
    );
    if let Some(active) = active_turn {
        turns.retain(|turn| turn.id != active.id);
        // Only id/order are observable to token attribution.
        turns.push(Turn {
            id: active.id.clone(),
            items: Vec::new(),
            items_view: codex_app_server_protocol_types::TurnItemsView::NotLoaded,
            error: None,
            status: active.status.clone(),
            started_at: None,
            completed_at: None,
            duration_ms: None,
            timing: None,
            surfaced_result: None,
        });
    }
    replay.into_snapshot(&turns)
}

pub(super) fn build_turns_with_token_usage_replay(
    rollout_items: &[RolloutItem],
) -> (Vec<Turn>, TokenUsageReplay) {
    let mut token_usage_replay = TokenUsageReplay::default();
    let turns = codex_app_server_protocol_projection::build_turns_from_rollout_items_with_observer(
        rollout_items.iter().filter(|item| is_persisted_rollout_item(item, ThreadHistoryMode::Legacy)),
        codex_app_server_protocol_types::TurnItemsView::Full,
        |builder, item, applied| {
            if !applied {
                token_usage_replay.observe_rollout_item(builder, item);
            } else if matches!(item, RolloutItem::EventMsg(EventMsg::ThreadRolledBack(_))) {
                // A removed turn's position may be reused by a later turn.
                // Prune before reuse, retaining only attributable survivors.
                token_usage_replay.prune_rolled_back_owners(builder);
            }
        },
    );
    (turns, token_usage_replay)
}

