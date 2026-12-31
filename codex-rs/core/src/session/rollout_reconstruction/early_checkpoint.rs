//! Restore the prior order only for the surviving, still unanswered early checkpoint.

use super::super::*;
use super::ReconstructedWindow;
use crate::compact::provenance;

pub(in crate::session) async fn recover_early_checkpoint(
    sess: &Session,
    turn: &TurnContext,
    records: &[RolloutItem],
    window: Option<ReconstructedWindow>,
    history: &[ResponseItem],
) -> Option<(ContextManager, ContextManager)> {
    let window_id = window.filter(|window| window.number != 0)?.ids.window_id.to_string();
    let (index, checkpoint) = records.iter().enumerate().rev().find_map(|(index, item)| {
        match item {
            RolloutItem::Compacted(checkpoint) if checkpoint.window_id == window_id => {
                Some((index, checkpoint))
            }
            _ => None,
        }
    })?;
    let receipt = &checkpoint.provenance;
    if receipt.operation.request[provenance::PREPARED_AHEAD].as_bool() != Some(true)
        || receipt.operation_id != window_id
        || receipt.thread_id != sess.thread_id.to_string()
        || receipt.incomplete_history
        || codex_rollout::ensure_rollout_source_integrity(records).is_err()
    {
        return None;
    }
    // A completed stream records a generation even without usage. Interrupted
    // tool continuations can also confirm the order; don't resurrect a fallback
    // across such a call, even if its turn was later rolled back. Pre-dispatch
    // markers, local steering and metered failures alone prove neither.
    if records[index + 1..].iter().any(|item| match item {
        RolloutItem::ReasoningGeneration(_) => true,
        RolloutItem::ResponseItem(response) => response.is_client_tool_call(),
        _ => false,
    }) {
        return None;
    }

    // Rebuild only what the commit replaced. The checkpoint's own tail is
    // already in that source; everything newer, including cold recovery
    // notices, must instead remain after the replacement on a retry.
    let prefix = provenance::replacement_prefix(checkpoint, history)?;
    let source = Session::reconstruct_rollout(
        &records[..index], turn.model_info.truncation_policy.into(), None,
    );
    let items = crate::image_preparation::prepare_response_items_async(source.history).await;
    if !provenance::source_matches(receipt, &items) {
        return None;
    }

    // Start both snapshots from the same state as the impending replace_history:
    // this binds the installed prefix to the live rewrite version, not the old
    // process's counter, and retains only tool pins applicable to each history.
    let mut installed = sess.clone_history().await;
    let mut before = installed.clone();
    before.replace(items);
    for (generation, usage) in source.reasoning_generations {
        before.restore_reasoning_generation(generation, usage.as_ref());
    }
    before.restore_reasoning_estimates(source.reasoning_estimates);
    installed.replace(prefix.to_vec());
    Some((before, installed))
}
