//! Request trimming and retained history around opaque remote checkpoints.

use crate::compact::build_compaction_initial_context;
use crate::compact::insert_compaction_initial_context;
use crate::context::world_state::WorldState;
use crate::context::world_state::WorldStateSnapshot;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_protocol::models::ResponseItem;

pub(crate) async fn process_compacted_history_with_retained_input(
    sess: &Session,
    turn_context: &TurnContext,
    checkpoint: ResponseItem,
    mut retained_input: Vec<ResponseItem>,
    world_state: &WorldState,
) -> codex_protocol::error::Result<(
    Vec<ResponseItem>,
    Option<WorldStateSnapshot>,
    Vec<codex_protocol::protocol::ContextFragmentDigest>,
)> {
    // Keep the current initial context before the retained tail and checkpoint.
    let (initial_context, world_state_baseline, fragment_digests) =
        build_compaction_initial_context(sess, turn_context, world_state).await;
    if !crate::compact::has_authoritative_task_state_context(&initial_context)
        && let Some(plan) = crate::compact::recovery::retained_plan_context(sess).await?
    {
        retained_input.push(plan);
    }

    retained_input.push(checkpoint);
    let history = sess.clone_history().await;
    let tool_history = history.tool_history_state();
    let mut reference_items = history.raw_items().to_vec();
    reference_items.extend(retained_input.iter().cloned());
    // Failure must reach the installer: the original history is not a new checkpoint.
    let artifact_pin_payload = sess
        .compaction_artifact_pins(&tool_history, &reference_items)
        .await?;
    if let Some(text) = artifact_pin_payload {
        retained_input.push(crate::compact::compaction_context_message(text));
    }
    Ok((
        insert_compaction_initial_context(retained_input, initial_context),
        world_state_baseline,
        fragment_digests,
    ))
}
