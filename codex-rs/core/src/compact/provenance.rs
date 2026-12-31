//! Host-owned replacement receipts for provider-native compaction.
//! Summary prose cannot establish source coordinates or source integrity.

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::CompactionOperation;
use codex_protocol::protocol::CompactionProvenance;
use codex_protocol::protocol::CompactionSummarySource;
use codex_protocol::protocol::CompactionTurnRange;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

/// Only settled-prefix replacements can require recovery in the original order.
pub(crate) const PREPARED_AHEAD: &str = "prepared_ahead";

const PREFIX: &str = "<compaction_provenance>\n";
const SUFFIX: &str = "\n</compaction_provenance>";
const EVIDENCE_NOTICE: &str = "Context was compacted. The summary may omit things and is not evidence; what it leaves out is not resolved.\n";

fn is_summary(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Compaction { .. })
}

pub(crate) fn provenance(item: &ResponseItem) -> Option<CompactionProvenance> {
    if !crate::stable_context::is_trusted_stable_context_item(item) {
        return None;
    }
    let ResponseItem::Message { role, content, .. } = item else {
        return None;
    };
    if role != "developer" {
        return None;
    }
    content.iter().find_map(|part| {
        let ContentItem::InputText { text } = part else {
            return None;
        };
        let json = text
            .strip_prefix(EVIDENCE_NOTICE)?
            .strip_prefix(PREFIX)?
            .strip_suffix(SUFFIX)?;
        serde_json::from_str::<CompactionProvenance>(json)
            .ok()
            .filter(|value| value.version == 1)
    })
}

fn is_history_notice(item: &ResponseItem) -> bool {
    codex_rollout::is_rollout_reconstruction_notice(item)
        || crate::session::is_plan_reconstruction_notice(item)
}

// Hash in place without allocating a second serialized copy of a large history.
fn digest(value: &impl Serialize) -> Result<String> {
    let mut hasher = Sha256::new();
    serde_json::to_writer(crate::digest_writer::DigestWriter(&mut hasher), value)
        .map_err(|error| CodexErr::Fatal(format!("failed to encode compaction source: {error}")))?;
    Ok(hex::encode(hasher.finalize()))
}

/// Compare the persisted items, not replay-only metadata such as tool success.
/// A rollback can remove an old process inventory and shift a suffix item
/// into the checkpoint's former extent.
pub(crate) fn replacement_prefix<'a>(
    checkpoint: &codex_protocol::protocol::CompactedItem,
    history: &'a [ResponseItem],
) -> Option<&'a [ResponseItem]> {
    let prefix = history.get(..checkpoint.replacement_history.len())?;
    if prefix.iter().find_map(provenance).as_ref() != Some(&checkpoint.provenance)
        || digest(&prefix).ok()? != digest(&checkpoint.replacement_history).ok()?
    {
        return None;
    }
    Some(prefix)
}

pub(crate) fn source_matches(receipt: &CompactionProvenance, items: &[ResponseItem]) -> bool {
    receipt.start_index == 0
        && receipt.end_index_exclusive == items.len()
        && digest(&items).is_ok_and(|hash| hash == receipt.source_sha256)
}

pub(crate) fn install(
    source: &[ResponseItem],
    replacement: &mut Vec<ResponseItem>,
    operation: CompactionOperation,
    operation_id: String,
    source_window_id: Option<String>,
    thread_id: String,
    turn_id: String,
) -> Result<CompactionProvenance> {
    let parents = source.iter().filter_map(provenance).collect::<Vec<_>>();
    let mut lineage_complete = parents.iter().all(|parent| parent.lineage_complete);
    let mut prior_summaries = Vec::new();
    let mut source_turns: Vec<CompactionTurnRange> = Vec::new();
    for (index, item) in source.iter().enumerate() {
        let owner = item.turn_id().map(str::to_owned);
        if let Some(range) = source_turns
            .last_mut()
            .filter(|range| range.turn_id == owner)
        {
            range.end_index_exclusive = index + 1;
        } else {
            source_turns.push(CompactionTurnRange {
                start_index: index,
                end_index_exclusive: index + 1,
                turn_id: owner,
            });
        }
        if is_summary(item) {
            let item_id = item.id().map(ToString::to_string);
            let parent = item_id.as_ref().and_then(|id| {
                parents
                    .iter()
                    .find(|parent| parent.summary_item_ids.contains(id))
            });
            lineage_complete &= parent.is_some();
            prior_summaries.push(CompactionSummarySource {
                source_index: index,
                item_id,
                sha256: digest(item)?,
                operation_id: parent.map(|parent| parent.operation_id.clone()),
            });
        }
    }
    // A provider's summary must not remove the loader's source-integrity facts.
    // Keep exact notice items (including authority, IDs and recovery directions).
    replacement.retain(|item| provenance(item).is_none());
    for notice in source.iter().filter(|item| is_history_notice(item)) {
        if !replacement.contains(notice) {
            replacement.push(notice.clone());
        }
    }
    let receipt = CompactionProvenance {
        version: 1,
        operation_id,
        operation,
        thread_id,
        turn_id: turn_id.clone(),
        source_window_id,
        start_index: 0,
        end_index_exclusive: source.len(),
        first_item_id: source
            .first()
            .and_then(ResponseItem::id)
            .map(ToString::to_string),
        last_item_id: source
            .last()
            .and_then(ResponseItem::id)
            .map(ToString::to_string),
        source_sha256: digest(&source)?,
        source_turns,
        prior_summaries,
        lineage_complete,
        incomplete_history: source.iter().any(is_history_notice)
            || parents.iter().any(|parent| parent.incomplete_history),
        summary_item_ids: replacement
            .iter()
            .filter(|item| is_summary(item))
            .filter_map(ResponseItem::id)
            .map(ToString::to_string)
            .collect(),
    };
    let json = serde_json::to_string(&receipt).map_err(|error| {
        CodexErr::Fatal(format!("failed to encode compaction provenance: {error}"))
    })?;
    let mut notice = crate::context_manager::updates::trusted_text_message(
        "developer",
        [format!("{EVIDENCE_NOTICE}{PREFIX}{json}{SUFFIX}")],
    );
    notice.set_turn_id_if_missing(&turn_id);
    // Keep host metadata before the handoff, not in its unconsumed user tail:
    // the existing reuse predicate must still recognize an unchanged summary.
    let insertion_index = replacement
        .iter()
        .position(is_summary)
        .unwrap_or(replacement.len());
    replacement.insert(insertion_index, notice);
    Ok(receipt)
}
