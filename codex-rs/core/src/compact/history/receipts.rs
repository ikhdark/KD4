use super::super::recovery::COMPACTION_RECOVERY_ARTIFACT_ID_ENVELOPE;
use super::super::recovery::compaction_text_recovery_sidecar_token_reserve;
use crate::stable_context::is_trusted_stable_context_item;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_utils_string::TokenCountEstimate;
use serde::Serialize;

use super::compaction_context_message;
use super::response_item_text_tokens;

const RECEIPT_SERIALIZES: &str = "compaction omission receipt must serialize";
const RECOVER_EXACT_TEXT: &str = "Recover exact text from the compaction recovery artifact.";

const COMPACT_TEXT_OMISSION_MARKER: &str = "codex_local_compaction_text_omission";
pub(in crate::compact) const COMPACT_TEXT_RECEIPT_MAX_TOKENS: usize = 1024;

#[derive(Debug, Serialize)]
pub(super) struct CompactionTextOmissionReceiptV1 {
    version: u8,
    kind: &'static str,
    role: &'static str,
    source_item_id: Option<String>,
    source_index: usize,
    recovery_selector: serde_json::Value,
    turn_id: Option<String>,
    original_tokens: usize,
    retained_tokens: usize,
    omitted_tokens: usize,
    unresolved: bool,
    /// Bound once the recovery artifact exists; `recovery_selector` is relative to it.
    artifact_id: Option<String>,
}

/// Omission receipts and recovery sidecars written by an earlier compaction.
/// They are bookkeeping, not user text: budgeting them as requests squeezes
/// real input, so every later compaction would cut the same message again and
/// emit another receipt, sidecar and artifact.
pub(super) fn is_compaction_text_bookkeeping_item(item: &ResponseItem) -> bool {
    let ResponseItem::Message { role, content, .. } = item else {
        return false;
    };
    role == "user"
        && !content.is_empty()
        && is_trusted_stable_context_item(item)
        && content.iter().all(|part| {
            matches!(part, ContentItem::InputText { text } if text.starts_with('{')
            && serde_json::from_str::<serde_json::Value>(text).is_ok_and(|value| {
                value["kind"] == COMPACT_TEXT_OMISSION_MARKER
                    || is_source_recovery_sidecar(&value)
            }))
        })
}

fn is_source_recovery_sidecar(value: &serde_json::Value) -> bool {
    value["kind"] == "local_compaction_text_recovery" && value["artifact_id"].is_string()
}

/// Bind this compaction's omission receipts to the artifact that holds their
/// exact text. Receipts carried from earlier compactions already name their own.
pub(crate) fn new_omission_receipt_ids(
    retained: &[ResponseItem],
    source: &[ResponseItem],
) -> std::collections::HashSet<codex_protocol::ResponseItemId> {
    let previous = source
        .iter()
        .filter_map(ResponseItem::id)
        .collect::<std::collections::HashSet<_>>();
    retained
        .iter()
        .filter_map(|item| {
            let id = item.id()?;
            (is_trusted_stable_context_item(item) && !previous.contains(id)).then(|| id.clone())
        })
        .collect()
}

pub(crate) fn bind_omission_receipts_to_recovery(
    history: &mut [ResponseItem],
    sidecar: &str,
    created_receipt_ids: &std::collections::HashSet<codex_protocol::ResponseItemId>,
) {
    let Some(artifact_id) = serde_json::from_str::<serde_json::Value>(sidecar)
        .ok()
        .and_then(|value| value["artifact_id"].as_str().map(str::to_owned))
    else {
        return;
    };
    let bound = format!("\"artifact_id\":{}", serde_json::Value::String(artifact_id));
    for item in history.iter_mut() {
        if !is_trusted_stable_context_item(item)
            || !item.id().is_some_and(|id| created_receipt_ids.contains(id))
        {
            continue;
        }
        let ResponseItem::Message { content, .. } = item else {
            continue;
        };
        for part in content {
            let ContentItem::InputText { text } = part else {
                continue;
            };
            let unbound = serde_json::from_str::<serde_json::Value>(text).is_ok_and(|value| {
                value["kind"] == COMPACT_TEXT_OMISSION_MARKER
                    && value
                        .get("artifact_id")
                        .is_some_and(serde_json::Value::is_null)
            });
            if unbound {
                // A quoted key inside a JSON string is escaped, so this token is the field.
                *text = text.replacen("\"artifact_id\":null", &bound, 1);
            }
        }
    }
}

enum OmissionReceiptCandidate<'a> {
    Inherited(&'a ResponseItem),
    New(Box<CompactionTextOmissionReceiptV1>, String),
}

fn bound_omission_receipt_tokens(text: &str) -> usize {
    // The native artifact ID is a canonical hyphenated UUID, whose JSON string
    // replaces the four-byte null. Estimate after that same-length substitution.
    TokenCountEstimate::from_byte_count(
        text.len() + COMPACTION_RECOVERY_ARTIFACT_ID_ENVELOPE.len() + 2 - "null".len(),
    )
    .tokens()
}

pub(super) fn retain_omission_receipts(
    source: &[ResponseItem],
    new_receipts: Vec<(usize, CompactionTextOmissionReceiptV1)>,
    source_sidecar_required: bool,
    retained: &mut Vec<(usize, ResponseItem)>,
) -> (bool, Vec<serde_json::Value>) {
    let new_omissions = !new_receipts.is_empty();
    // Try inherited material before new reports, then restore source order when
    // merging the retained items. Preserve old messages and IDs byte-for-byte.
    let candidates = source
        .iter()
        .enumerate()
        .filter(|(_, item)| is_compaction_text_bookkeeping_item(item))
        .map(|(index, item)| {
            (
                index,
                response_item_text_tokens(item),
                OmissionReceiptCandidate::Inherited(item),
            )
        })
        .chain(new_receipts.into_iter().map(|(index, receipt)| {
            let text = serde_json::to_string(&receipt)
                .unwrap_or_else(|error| panic!("{RECEIPT_SERIALIZES}: {error:?}"));
            (
                index,
                bound_omission_receipt_tokens(&text),
                OmissionReceiptCandidate::New(Box::new(receipt), text),
            )
        }))
        .collect::<Vec<_>>();
    let all_tokens = candidates
        .iter()
        .map(|(_, tokens, _)| *tokens)
        .fold(0usize, usize::saturating_add);
    let mut remaining = COMPACT_TEXT_RECEIPT_MAX_TOKENS;
    // Do not reserve space on an unchanged rebuild whose existing envelope
    // already fits: it owns its locators and needs no new recovery generation.
    if source_sidecar_required || new_omissions || all_tokens > remaining {
        remaining = remaining.saturating_sub(compaction_text_recovery_sidecar_token_reserve());
    }
    if all_tokens > remaining {
        // A bounded count and the final fixed-width artifact ID make this a
        // conservative reservation, including when overflow is inherited.
        remaining =
            remaining.saturating_sub(bound_omission_receipt_tokens(&omission_aggregate(usize::MAX)));
    }

    let mut overflow = Vec::new();
    let mut first_omitted_index = None;
    let mut omitted_messages = 0;
    for (index, tokens, candidate) in candidates {
        if tokens <= remaining {
            remaining -= tokens;
            let item = match candidate {
                OmissionReceiptCandidate::Inherited(item) => item.clone(),
                OmissionReceiptCandidate::New(_, text) => compaction_context_message(text),
            };
            retained.push((index, item));
        } else {
            match candidate {
                OmissionReceiptCandidate::Inherited(ResponseItem::Message { content, .. }) => {
                    // Every part passed recognition. Archive all parts in order,
                    // keeping inherited artifact IDs and selectors as they were.
                    overflow.extend(content.iter().map(|part| {
                        let ContentItem::InputText { text } = part else {
                            unreachable!("bookkeeping must contain only input text");
                        };
                        serde_json::from_str::<serde_json::Value>(text)
                            .unwrap_or_else(|error| panic!("recognized compaction bookkeeping must be valid JSON: {error:?}"))
                    }));
                }
                OmissionReceiptCandidate::Inherited(_) => {
                    unreachable!("bookkeeping must be a message");
                }
                OmissionReceiptCandidate::New(receipt, _) => {
                    // Fresh records already have structured selectors; serialize
                    // them directly into the recovery archive, without reparsing.
                    overflow.push(
                        serde_json::to_value(receipt)
                            .unwrap_or_else(|error| panic!("{RECEIPT_SERIALIZES}: {error:?}")),
                    );
                }
            }
            first_omitted_index.get_or_insert(index);
            omitted_messages += 1;
        }
    }
    if let Some(index) = first_omitted_index {
        retained.push((
            index,
            compaction_context_message(omission_aggregate(omitted_messages)),
        ));
    }
    (new_omissions || !overflow.is_empty(), overflow)
}

fn omission_aggregate(omitted_messages: usize) -> String {
    serde_json::json!({
        "kind": COMPACT_TEXT_OMISSION_MARKER,
        "unresolved": true,
        "additional_omitted_messages": omitted_messages,
        "artifact_id": serde_json::Value::Null,
        "instruction": RECOVER_EXACT_TEXT,
    })
    .to_string()
}

pub(in crate::compact) fn omission_receipt_envelope_tokens(items: &[ResponseItem]) -> usize {
    items
        .iter()
        .filter(|item| is_compaction_text_bookkeeping_item(item))
        .map(response_item_text_tokens)
        .fold(0usize, usize::saturating_add)
}

pub(super) fn compaction_text_omission_receipt(
    role: &'static str,
    source_item_id: Option<String>,
    source_index: usize,
    recovery_index: usize,
    turn_id: Option<String>,
    original_tokens: usize,
    retained_tokens: usize,
) -> CompactionTextOmissionReceiptV1 {
    CompactionTextOmissionReceiptV1 {
        version: 1,
        kind: COMPACT_TEXT_OMISSION_MARKER,
        role,
        source_item_id,
        source_index,
        recovery_selector: serde_json::json!({"kind":"json_pointer", "pointer":format!("/items/{recovery_index}")}),
        turn_id,
        original_tokens,
        retained_tokens,
        omitted_tokens: original_tokens.saturating_sub(retained_tokens),
        unresolved: true,
        artifact_id: None,
    }
}
