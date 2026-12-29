//! Owns removing the status watch of an agent that is no longer loaded.

use std::sync::Arc;

use codex_core::ThreadManager;
use codex_protocol::items::TurnItem as CoreTurnItem;
use codex_protocol::protocol::SubAgentActivityKind;

use crate::thread_status::ThreadWatchManager;

pub(in crate::bespoke_event_handling) async fn apply_canonical_item_completed_side_effects(
    thread_manager: &Arc<ThreadManager>,
    thread_watch_manager: &ThreadWatchManager,
    item: &CoreTurnItem,
) {
    let CoreTurnItem::SubAgentActivity(activity) = item else {
        return;
    };
    if activity.kind != SubAgentActivityKind::Interrupted {
        return;
    }
    if thread_manager.get_thread(activity.agent_thread_id).await.is_err() {
        thread_watch_manager
            .remove_thread(&activity.agent_thread_id.to_string())
            .await;
    }
}
