//! Selects and rebuilds bounded compaction history without performing I/O.
//!
//! Owns unresolved-call retention, message budgets (`history/allocation.rs`),
//! and omission receipts (`history/receipts.rs`).
//! Remote execution lives in `remote.rs`, durable recovery in `recovery.rs`,
//! and installation of the replacement history in `session/history_replacement.rs`.

mod allocation;
mod receipts;

use allocation::append_bounded_agent_messages_with_indices;
use allocation::append_bounded_user_messages;

use receipts::compaction_text_omission_receipt;
use receipts::is_compaction_text_bookkeeping_item;
use receipts::retain_omission_receipts;
pub(crate) use receipts::bind_omission_receipts_to_recovery;
pub(crate) use receipts::new_omission_receipt_ids;
pub(super) use receipts::COMPACT_TEXT_RECEIPT_MAX_TOKENS;
pub(super) use receipts::omission_receipt_envelope_tokens;

use std::collections::HashSet;
use std::sync::Arc;

use codex_prompts::COMPACT_TASK_STATE_MAX_TOKENS;
use crate::context::is_startup_contextual_user_fragment;
use crate::stable_context::is_trusted_stable_context_item;
use crate::stable_context::project_compaction_context;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::ContentItem;
use codex_protocol::models::InternalChatMessageMetadataPassthrough;
use codex_protocol::models::ResponseItem;
use codex_utils_image::MAX_PROMPT_IMAGE_SOURCE_BYTES;
use codex_utils_output_truncation::approx_token_count;
use codex_utils_output_truncation::truncate_text_to_token_ceiling;

const MAX_RETAINED_USER_IMAGES: usize = 8;
const MAX_RETAINED_USER_IMAGE_BYTES: usize =
    MAX_PROMPT_IMAGE_SOURCE_BYTES / 3 * 4 + 4096;
const COMPACT_IMAGE_OMISSION_MARKER: &str =
    "[codex-local-compaction omitted user images: limits exceeded]";

pub(crate) struct CompactedUserMessage<'a> {
    source_item_id: Option<String>,
    content: Vec<&'a ContentItem>,
    internal_chat_message_metadata_passthrough: Option<InternalChatMessageMetadataPassthrough>,
}

pub(crate) struct TaskInputCheckpoint {
    pub(crate) items: Vec<ResponseItem>,
    pub(crate) retained_images: usize,
    pub(crate) omitted_images: usize,
    pub(crate) omitted_text: bool,
    pub(crate) overflow_omissions: Vec<serde_json::Value>,
}

impl TaskInputCheckpoint {
    pub(crate) fn needs_source_recovery(&self) -> bool {
        self.omitted_text || self.omitted_images > 0
    }
}

const COMPACT_USER_MESSAGE_MAX_TOKENS: usize = 16_000;
const COMPACT_AGENT_MESSAGE_MAX_TOKENS: usize = 8_000;

pub(crate) fn strip_compaction_startup_envelopes(
    items: impl Into<Arc<[ResponseItem]>>,
) -> Vec<ResponseItem> {
    filter_compaction_startup_envelopes(project_compaction_context(items.into()))
}

fn filter_compaction_startup_envelopes(
    items: impl IntoIterator<Item = ResponseItem>,
) -> Vec<ResponseItem> {
    items
        .into_iter()
        .filter_map(|item| {
            let trusted = is_trusted_stable_context_item(&item);
            match item {
                ResponseItem::Message {
                    id,
                    role,
                    mut content,
                    phase,
                    internal_chat_message_metadata_passthrough,
                } if role == "user" && trusted => {
                    content.retain(|part| {
                        !is_startup_contextual_user_fragment(part)
                            || is_selected_skill_fragment(part)
                    });
                    (!content.is_empty()).then_some(ResponseItem::Message {
                        id,
                        role,
                        content,
                        phase,
                        internal_chat_message_metadata_passthrough,
                    })
                }
                item => Some(item),
            }
        })
        .collect()
}

fn is_selected_skill_fragment(part: &ContentItem) -> bool {
    use crate::context::ContextualUserFragment;
    matches!(part, ContentItem::InputText { text } if crate::context::SkillInjection::matches_text(text))
}

fn is_selected_skill_item(item: &ResponseItem) -> bool {
    is_trusted_stable_context_item(item)
        && matches!(item, ResponseItem::Message { content, .. }
            if !content.is_empty() && content.iter().all(is_selected_skill_fragment))
}

pub fn content_items_to_text(content: &[ContentItem]) -> Option<String> {
    let mut pieces = Vec::new();
    for item in content {
        match item {
            ContentItem::InputText { text }
            | ContentItem::OutputText { text }
            | ContentItem::Refusal { refusal: text } => {
                if !text.is_empty() {
                    pieces.push(text.as_str());
                }
            }
            ContentItem::InputImage { .. } => {}
        }
    }
    if pieces.is_empty() {
        None
    } else {
        Some(pieces.join("\n"))
    }
}

fn collect_user_messages_with_indices(
    items: &[ResponseItem],
) -> Vec<(usize, CompactedUserMessage<'_>)> {
    let mut seen_task_state = false;
    let mut messages = items
        .iter()
        .enumerate()
        .rev()
        .filter_map(|(index, item)| match item {
            ResponseItem::Message {
                id,
                role,
                content,
                internal_chat_message_metadata_passthrough,
                ..
            } if role == "user" => {
                if is_selected_skill_item(item)
                    || is_compaction_text_bookkeeping_item(item)
                    || image_omission_count(item).is_some()
                {
                    return None;
                }
                // A fragment supersedes only older task-state fragments, never
                // other user text or images sharing the same message.
                let mut retained = content
                    .iter()
                    .rev()
                    .filter(|part| {
                        !is_trusted_stable_context_item(item)
                            || retain_latest_task_state_fragment(part, &mut seen_task_state)
                    })
                    .collect::<Vec<_>>();
                retained.reverse();
                if retained.is_empty() && !content.is_empty() {
                    return None;
                }
                // Compaction is not a UI projection: path/number wrappers are
                // part of the image's model-visible source identity.
                let content = retained
                    .into_iter()
                    .filter(|part| {
                        matches!(part, ContentItem::InputText { .. } | ContentItem::InputImage { .. })
                    })
                    .collect();
                Some((
                    index,
                    CompactedUserMessage {
                        source_item_id: id.as_ref().map(ToString::to_string),
                        content,
                        internal_chat_message_metadata_passthrough:
                            internal_chat_message_metadata_passthrough.clone(),
                    },
                ))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    messages.reverse();
    messages
}

// Call in reverse chronological order, including within mixed-content messages.
fn retain_latest_task_state_fragment(part: &ContentItem, seen: &mut bool) -> bool {
    use crate::context::ContextualUserFragment;
    use crate::context::world_state::TaskState;
    if let ContentItem::InputText { text } = part
        && TaskState::matches_text(text)
    {
        return !std::mem::replace(seen, true);
    }
    true
}

fn ambiguous_compaction_calls(
    items: &[ResponseItem],
    pairs: &[Option<usize>],
    output_start: usize,
) -> std::collections::HashSet<usize> {
    let mut next_ambiguous_outputs = std::collections::HashSet::new();
    let mut calls = std::collections::HashSet::new();
    for (index, item) in items.iter().enumerate().rev() {
        let Some((kind, call, id)) = crate::tool_occurrence::history_identity(item) else {
            continue;
        };
        let key = (kind, id);
        if call {
            if pairs[index].is_none() && next_ambiguous_outputs.contains(&key) {
                calls.insert(index);
            }
        } else if index >= output_start && pairs[index].is_none() {
            next_ambiguous_outputs.insert(key);
        } else {
            next_ambiguous_outputs.remove(&key);
        }
    }
    // An unpaired call can only belong to the next same-kind result, not a
    // later reuse of the ID. Preserve all ambiguous candidates, not a guessed pair.
    calls
}

fn is_interruption_boundary(item: &ResponseItem) -> bool {
    use crate::context::ContextualUserFragment;

    // Process-loss recovery appends timing and replay evidence after the marker.
    matches!(item, ResponseItem::Message { role, content, .. }
        if role == "developer" && matches!(content.first(),
            Some(ContentItem::InputText { text }) if crate::context::TurnAborted::matches_text(text)))
}

pub(super) fn source_observations(
    items: &[ResponseItem],
    window_start: usize,
    projected_items: &[ResponseItem],
) -> Vec<ResponseItem> {
    // Expired advice is developer-only: it cannot change call pairing, model
    // boundaries, or summary identity. Select in the source index space before
    // cloning, then apply the history owner's exact advice-retention predicate.
    let end = compaction_tail_start(items);
    let pairs = crate::tool_occurrence::pairs(items);
    let ambiguous_calls = ambiguous_compaction_calls(items, &pairs, end);
    let trimmed = !std::ptr::eq(items, projected_items);
    crate::context_manager::current_turn_advice_items(items)
        .filter(|(index, item)| {
            // A search receipt can replace even an unread output for request fit.
            // Its hash alone cannot restore the original result set.
            if trimmed
                && matches!(item, ResponseItem::ToolSearchOutput { .. })
                && projected_items.get(*index) != Some(*item)
            {
                return true;
            }
            // A tail phase checkpoint still retires consumed outputs above it;
            // a pinned summarizer input applies it as sampling did.
            (*index < end
                || crate::tool_history::phase_checkpoint_ids(item).is_some())
                && !pairs[*index].is_some_and(|paired| *index < end && paired >= end)
                && !ambiguous_calls.contains(index)
                // Earlier handoffs have their own archives. Carried tool results
                // and interruption boundaries are archived only on consumption,
                // even when they precede the previous opaque checkpoint.
                && (compaction_output_call_id(item).is_some()
                    || is_interruption_boundary(item)
                    || (*index >= window_start
                        && matches!(item, ResponseItem::Message { role, .. } if role == "assistant")))
        })
        .map(|(_, item)| item.clone())
        .collect()
}

fn compaction_tail_start(items: &[ResponseItem]) -> usize {
    items
        .iter()
        .rposition(is_compaction_model_generated_item)
        .map_or(0, |index| index + 1)
}

fn compaction_tail_dependencies(items: &[ResponseItem], tail_start: usize) -> HashSet<usize> {
    let pairs = crate::tool_occurrence::pairs(items);
    let mut calls = ambiguous_compaction_calls(items, &pairs, tail_start);
    calls.extend(
        pairs[tail_start..]
            .iter()
            .flatten()
            .copied()
            .filter(|&index| index < tail_start),
    );
    calls
}

pub(super) fn compaction_output_call_id(item: &ResponseItem) -> Option<&str> {
    let (_, call, id) = crate::tool_occurrence::history_identity(item)?;
    (!call).then_some(id)
}

pub(super) fn is_compaction_model_generated_item(item: &ResponseItem) -> bool {
    match item {
        ResponseItem::Message { role, .. } => role == "assistant",
        ResponseItem::Reasoning { .. }
        | ResponseItem::FunctionCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::ImageGenerationCall { .. }
        | ResponseItem::CustomToolCall { .. } => true,
        // The installer puts the opaque checkpoint after the unread tail.
        // A second compaction is not evidence of ordinary sampling in between.
        ResponseItem::Compaction { .. }
        | ResponseItem::CompactionTrigger { .. }
        | ResponseItem::ConfigurationUpdate { .. }
        | ResponseItem::AdditionalTools { .. }
        | ResponseItem::FunctionCallOutput { .. }
        | ResponseItem::ToolSearchOutput { .. }
        | ResponseItem::CustomToolCallOutput { .. }
        | ResponseItem::AgentMessage { .. }
        | ResponseItem::Other => false,
    }
}

pub(super) fn compaction_image_omission_marker(count: usize) -> String {
    format!("{COMPACT_IMAGE_OMISSION_MARKER} Omitted image count: {count}.")
}

fn image_omission_count(item: &ResponseItem) -> Option<usize> {
    let ResponseItem::Message { role, content, .. } = item else {
        return None;
    };
    if role != "user" || !is_trusted_stable_context_item(item) {
        return None;
    }
    let [ContentItem::InputText { text }] = content.as_slice() else {
        return None;
    };
    parse_image_omission_count(text)
}

pub(super) fn parse_image_omission_count(text: &str) -> Option<usize> {
    text.strip_prefix(COMPACT_IMAGE_OMISSION_MARKER)?
        .strip_prefix(" Omitted image count: ")?
        .strip_suffix('.')?
        .parse()
        .ok()
}

pub(super) fn inherited_image_omission_count(items: &[ResponseItem]) -> usize {
    items
        .iter()
        .filter_map(image_omission_count)
        .fold(0, usize::saturating_add)
}

/// Generated sidecars are context, not a new user turn that expires selected skills.
pub(crate) fn compaction_context_message(text: String) -> ResponseItem {
    let mut item = ResponseItem::Message {
        id: None,
        role: "user".to_string(),
        content: vec![ContentItem::InputText { text }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    };
    crate::stable_context::mark_trusted_stable_context_item(&mut item);
    item
}

/// Preserve the actual user requests and the latest
/// assistant handoff as well as the unconsumed tail. A model-generated boundary
/// means input was observed, not that the requested work was completed.
pub(crate) fn task_compaction_items(items: &[ResponseItem]) -> Vec<ResponseItem> {
    let tail_start = compaction_tail_start(items);
    let tail_dependencies = compaction_tail_dependencies(items, tail_start);
    let latest_assistant = items.iter().rposition(
        |item| matches!(item, ResponseItem::Message { role, .. } if role == "assistant"),
    );
    let mut retained = strip_compaction_startup_envelopes(
        crate::context_manager::current_turn_advice_items(items)
            .filter(|(index, item)| {
                (*index >= tail_start && !matches!(item, ResponseItem::Compaction { .. }))
                    // Bring only prerequisite calls across the consumed boundary.
                    // An interval starting at a late result's call can import unrelated
                    // consumed results, even without their already-retired calls.
                    || tail_dependencies.contains(index)
                    // Native messages keep their role and provenance and still
                    // pass through the bounded agent allocator and exact omission
                    // accounting. Consumed does not mean an instruction expired.
                    // Admit all native directions conservatively: this selector
                    // has no authenticated session ancestry context.
                    || matches!(item, ResponseItem::AgentMessage { .. })
                    || crate::session::is_unified_exec_resume_invalidation(item)
                    || codex_rollout::is_rollout_reconstruction_notice(item)
                    || crate::stable_context::is_unsettled_tool_recovery_notice(item)
                    || Some(*index) == latest_assistant
                    || is_selected_skill_item(item)
                    || codex_conversation::user_decision::AcceptedUserDecision::is_native_snapshot(item)
                    || matches!(item, ResponseItem::Message { role, .. } if role == "user")
            })
            .map(|(_, item)| item.clone())
            .collect::<Vec<_>>(),
    );
    let mut seen_task_state = false;
    retained.reverse();
    retained.retain_mut(|item| {
        let trusted = is_trusted_stable_context_item(item);
        if let ResponseItem::Message { role, content, .. } = item {
            content.reverse();
            content.retain(|part| {
                (role != "user"
                    || !trusted
                    || retain_latest_task_state_fragment(part, &mut seen_task_state))
                    && !(trusted
                        && matches!(part, ContentItem::InputText { text }
                if text.starts_with("<codex_internal_context source=\"compaction_plan\">")
                    // Stripped startup envelopes include the AGENTS.md body these diffs apply to.
                    || crate::context::world_state::AgentsMdState::is_update_text(text)
                    || is_artifact_pin_text(text)))
            });
            content.reverse();
            return !content.is_empty();
        }
        true
    });
    retained.reverse();
    retained
}

/// Earlier pin sidecars are superseded: each compaction rebuilds one current pin set from
/// every reference in the source history, including references inside earlier pin sets.
fn is_artifact_pin_text(text: &str) -> bool {
    text.starts_with('{')
        && text.contains("\"tool_history_artifact_pins\"")
        && serde_json::from_str::<serde_json::Value>(text)
            .is_ok_and(|value| value["kind"] == "tool_history_artifact_pins")
}

pub(super) fn build_task_input_checkpoint_with_details(
    task_items: &[ResponseItem],
    has_source_observations: bool,
) -> TaskInputCheckpoint {
    let (mut history, retained_images, omitted_images, _, omitted_text, overflow_omissions) =
        build_bounded_input_history(task_items, true, has_source_observations);
    let total_omitted_images =
        inherited_image_omission_count(task_items).saturating_add(omitted_images);
    if total_omitted_images > 0 {
        history.push(compaction_context_message(
            compaction_image_omission_marker(total_omitted_images),
        ));
    }
    TaskInputCheckpoint {
        items: history,
        retained_images,
        omitted_images,
        omitted_text,
        overflow_omissions,
    }
}

pub(super) fn build_bounded_input_history(
    unresolved: impl AsRef<[ResponseItem]>,
    retain_handoff: bool,
    has_source_observations: bool,
) -> (Vec<ResponseItem>, usize, usize, bool, bool, Vec<serde_json::Value>) {
    let unresolved = unresolved.as_ref();
    // Recovery stores only messages. Compute its indexes from the same input
    // before tool calls are filtered, rather than treating source indexes as
    // positions in the compact recovery array.
    let mut recovery_count = 0usize;
    let recovery_indexes = unresolved
        .iter()
        .map(|item| {
            let index = recovery_count;
            recovery_count += usize::from(matches!(
                item,
                ResponseItem::Message { .. } | ResponseItem::AgentMessage { .. }
            ));
            index
        })
        .collect::<Vec<_>>();
    let (user_source_indices, messages): (Vec<_>, Vec<_>) =
        collect_user_messages_with_indices(unresolved)
            .into_iter()
            .unzip();
    let (user_items, retained_image_count, omitted_image_count, selected_user_indices) =
        append_bounded_user_messages(
            Vec::new(),
            &messages,
            COMPACT_USER_MESSAGE_MAX_TOKENS,
            MAX_RETAINED_USER_IMAGES,
            MAX_RETAINED_USER_IMAGE_BYTES,
        );
    let (agent_items, agent_source_indices) =
        append_bounded_agent_messages_with_indices(unresolved, COMPACT_AGENT_MESSAGE_MAX_TOKENS);
    let selected_user_source_indices = selected_user_indices
        .iter()
        .map(|user_index| user_source_indices[*user_index]);
    let mut indexed_items = selected_user_source_indices
        .zip(user_items)
        .chain(agent_source_indices.into_iter().zip(agent_items))
        .collect::<Vec<_>>();

    let retained_tokens_by_index = indexed_items
        .iter()
        .map(|(index, item)| {
            (
                *index,
                response_item_text_tokens(item).saturating_add(agent_message_text_tokens(item)),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut new_receipts = Vec::new();
    // Preserve the runtime boundary in source order. Moving it after post-resume
    // command receipts could incorrectly invalidate a newly returned handle.
    indexed_items.extend(
        unresolved
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                crate::session::is_unified_exec_resume_invalidation(item)
                    || is_interruption_boundary(item)
                    || codex_rollout::is_rollout_reconstruction_notice(item)
                    || crate::stable_context::is_unsettled_tool_recovery_notice(item)
                    || is_selected_skill_item(item)
                    || codex_conversation::user_decision::AcceptedUserDecision::is_native_snapshot(
                        item,
                    )
            })
            // Keep developer boundaries and native provenance intact. Receipt
            // projection still controls which metadata reaches the model.
            .map(|(index, item)| (index, item.clone())),
    );
    let latest_assistant = unresolved.iter().rposition(
        |item| matches!(item, ResponseItem::Message { role, .. } if role == "assistant"),
    );
    for (source_index, item) in unresolved.iter().enumerate().filter(|(index, _)| {
        retain_handoff && Some(*index) == latest_assistant
    }) {
        let ResponseItem::Message { role, content, .. } = item else {
            continue;
        };
        let Some(text) = content_items_to_text(content) else {
            continue;
        };
        let bounded = truncate_text_to_token_ceiling(&text, COMPACT_TASK_STATE_MAX_TOKENS);
        let mut retained = item.clone();
        if bounded != text
            && let ResponseItem::Message { content, .. } = &mut retained
        {
            *content = vec![if role == "assistant" {
                ContentItem::OutputText {
                    text: bounded.clone(),
                }
            } else {
                ContentItem::InputText {
                    text: bounded.clone(),
                }
            }];
        }
        indexed_items.push((source_index, retained));
        if bounded != text {
            new_receipts.push((
                source_index,
                compaction_text_omission_receipt(
                    if role == "assistant" {
                        "assistant"
                    } else {
                        "user"
                    },
                    item.id().map(ToString::to_string),
                    source_index,
                    recovery_indexes[source_index],
                    item.turn_id().map(str::to_string),
                    approx_token_count(&text),
                    approx_token_count(&bounded),
                ),
            ));
        }
    }
    let mut omitted_user_text = false;
    for (user_index, message) in messages.iter().enumerate() {
        let source_index = user_source_indices[user_index];
        let original_tokens = compacted_user_message_text_tokens(message);
        let retained_tokens = retained_tokens_by_index
            .get(&source_index)
            .copied()
            .unwrap_or(0);
        if retained_tokens < original_tokens {
            omitted_user_text = true;
            new_receipts.push((
                source_index,
                compaction_text_omission_receipt(
                    "user",
                    message.source_item_id.clone(),
                    source_index,
                    recovery_indexes[source_index],
                    message
                        .internal_chat_message_metadata_passthrough
                        .as_ref()
                        .and_then(|metadata| metadata.turn_id.clone()),
                    original_tokens,
                    retained_tokens,
                ),
            ));
        }
    }

    for (source_index, item) in unresolved.iter().enumerate() {
        let ResponseItem::AgentMessage {
            id,
            internal_chat_message_metadata_passthrough,
            ..
        } = item
        else {
            continue;
        };
        let original_tokens = agent_message_text_tokens(item);
        let retained_tokens = retained_tokens_by_index
            .get(&source_index)
            .copied()
            .unwrap_or(0);
        if retained_tokens < original_tokens {
            new_receipts.push((
                source_index,
                compaction_text_omission_receipt(
                    "agent",
                    id.as_ref().map(ToString::to_string),
                    source_index,
                    recovery_indexes[source_index],
                    internal_chat_message_metadata_passthrough
                        .as_ref()
                        .and_then(|metadata| metadata.turn_id.clone()),
                    original_tokens,
                    retained_tokens,
                ),
            ));
        }
    }

    let (omitted_text, overflow_omissions) = retain_omission_receipts(
        unresolved,
        new_receipts,
        has_source_observations || omitted_image_count > 0,
        &mut indexed_items,
    );
    let pairs = crate::tool_occurrence::pairs(unresolved);
    let ambiguous_calls = ambiguous_compaction_calls(unresolved, &pairs, 0);
    for (source_index, item) in unresolved.iter().enumerate() {
        let Some((_, call, _)) = crate::tool_occurrence::history_identity(item) else {
            continue;
        };
        // Preserve orphan results too; only calls need a corresponding output.
        if !call || pairs[source_index].is_some() || ambiguous_calls.contains(&source_index) {
            indexed_items.push((source_index, item.clone()));
        }
    }
    indexed_items.sort_by_key(|(index, _)| *index);
    let history = indexed_items.into_iter().map(|(_, item)| item).collect();
    (
        history,
        retained_image_count,
        omitted_image_count,
        omitted_user_text,
        omitted_text,
        overflow_omissions,
    )
}

fn compacted_user_message_text_tokens(message: &CompactedUserMessage<'_>) -> usize {
    message
        .content
        .iter()
        .filter_map(|&item| match item {
            ContentItem::InputText { text } => Some(approx_token_count(text)),
            _ => None,
        })
        .fold(0usize, usize::saturating_add)
}

fn response_item_text_tokens(item: &ResponseItem) -> usize {
    match item {
        ResponseItem::Message { content, .. } => content
            .iter()
            .filter_map(|item| match item {
                ContentItem::InputText { text }
                | ContentItem::OutputText { text }
                | ContentItem::Refusal { refusal: text } => Some(approx_token_count(text)),
                ContentItem::InputImage { .. } => None,
            })
            .fold(0usize, usize::saturating_add),
        _ => 0,
    }
}

fn agent_message_text_tokens(item: &ResponseItem) -> usize {
    let ResponseItem::AgentMessage { content, .. } = item else {
        return 0;
    };
    content
        .iter()
        .map(|item| match item {
            AgentMessageInputContent::InputText { text } => approx_token_count(text),
            AgentMessageInputContent::EncryptedContent { encrypted_content } => {
                approx_token_count(encrypted_content)
            }
        })
        .fold(0usize, usize::saturating_add)
}

pub(crate) fn has_authoritative_task_state_context(items: &[ResponseItem]) -> bool {
    items.iter().any(|item| {
        is_trusted_stable_context_item(item)
            && matches!(item,
        ResponseItem::Message { content, .. } if content.iter().any(|part| matches!(part,
            ContentItem::InputText { text } if text.starts_with("<codex_task_state>"))))
    })
}

pub(crate) fn insert_compaction_initial_context(
    mut compacted_history: Vec<ResponseItem>,
    mut initial_context: Vec<ResponseItem>,
) -> Vec<ResponseItem> {
    // A new owner snapshot supersedes earlier inventories, including an empty
    // snapshot. Never retain a stale running observation beside the new one.
    compacted_history
        .retain(|item| !crate::unified_exec::process_inventory::is_process_inventory(item));
    if has_authoritative_task_state_context(&initial_context) {
        compacted_history.retain_mut(|item| {
            if !is_trusted_stable_context_item(item) {
                return true;
            }
            let ResponseItem::Message { content, .. } = item else {
                return true;
            };
            content.retain(|part| {
                !matches!(part, ContentItem::InputText { text }
                if text.starts_with("<codex_task_state>")
                    || text.starts_with("<codex_internal_context source=\"compaction_plan\">"))
            });
            !content.is_empty()
        });
    }
    initial_context.extend(compacted_history);
    initial_context
}
