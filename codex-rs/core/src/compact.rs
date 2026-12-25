//! Provider-native compaction and the durable context it retains.

pub(crate) mod ahead;
pub(crate) mod analytics;
mod history;
pub(crate) mod inline;
pub(crate) mod provenance;
mod recovery;
pub(crate) mod remote;

pub use history::content_items_to_text;
pub(crate) use recovery::UNREAD_TOOL_OUTPUT_KIND;
pub(crate) use history::compaction_context_message;
pub(crate) use history::has_authoritative_task_state_context;
pub(crate) use history::insert_compaction_initial_context;

use crate::context::world_state::WorldState;
use crate::context::world_state::WorldStateSnapshot;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_protocol::models::ResponseItem;

pub(crate) async fn build_compaction_initial_context(
    sess: &Session,
    turn_context: &TurnContext,
    world_state: &WorldState,
) -> (
    Vec<ResponseItem>,
    Option<WorldStateSnapshot>,
    Vec<codex_protocol::protocol::ContextFragmentDigest>,
) {
    let (mut items, delivered_snapshot, fragment_digests) = sess
        .build_initial_context_with_world_state_and_provenance(turn_context, world_state)
        .await;
    if let Some(inventory) = sess
        .services
        .unified_exec_manager
        .compaction_process_inventory()
        .await
    {
        items.push(inventory);
    }
    (items, Some(delivered_snapshot), fragment_digests)
}
