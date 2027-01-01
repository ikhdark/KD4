//! Selects and rebuilds bounded compaction history without performing I/O.
//!
//! Owns unresolved-call retention, message budgets (`history/allocation.rs`),
//! and omission receipts (`history/receipts.rs`).
//! Remote execution lives in `remote.rs`, durable recovery in `recovery.rs`,
//! and installation of the replacement history in `session/history_replacement.rs`.

mod allocation;
mod archive_index;
pub(super) use archive_index::index_archive;
mod image_omissions;
mod receipts;
mod unread_tail;

use allocation::append_bounded_agent_messages;
use allocation::append_bounded_user_messages;

use receipts::compaction_text_omission_receipt;
use receipts::is_compaction_text_bookkeeping_item;
use receipts::retain_omission_receipts;
pub(crate) use receipts::bind_omission_receipts_to_recovery;
pub(crate) use receipts::new_omission_receipt_ids;
pub(super) use receipts::COMPACT_TEXT_RECEIPT_MAX_TOKENS;
pub(super) use receipts::omission_receipt_envelope_tokens;

use codex_prompts::COMPACT_TASK_STATE_MAX_TOKENS;
use crate::context::is_startup_contextual_user_fragment;
use crate::stable_context::is_trusted_stable_context_item;
use crate::stable_context::project_compaction_context;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::ContentItem;
use codex_protocol::models::InternalChatMessageMetadataPassthrough;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use codex_utils_image::MAX_PROMPT_IMAGE_SOURCE_BYTES;
use codex_utils_output_truncation::approx_token_count;
use codex_utils_output_truncation::truncate_text_to_token_ceiling;
pub(super) use image_omissions::compaction_image_omission_marker;
pub(super) use image_omissions::inherited_image_omission_count;
pub(super) use unread_tail::defer_unread_compaction_items;
pub(super) use unread_tail::ObservationKind;
pub(super) use unread_tail::source_observations;
use image_omissions::image_omission_count;
use unread_tail::ambiguous_compaction_calls;
use unread_tail::compaction_tail_dependencies;
use unread_tail::compaction_tail_start;
use unread_tail::is_interruption_boundary;

const COMPACTION_PLAN_OPEN: &str = "<codex_internal_context source=\"compaction_plan\">";
const MAX_RETAINED_USER_IMAGES: usize = 8;
const MAX_RETAINED_USER_IMAGE_BYTES: usize =
    MAX_PROMPT_IMAGE_SOURCE_BYTES / 3 * 4 + 4096;

struct CompactedUserMessage<'a> {
    source_index: usize,
    source_item_id: Option<&'a codex_protocol::ResponseItemId>,
    is_request: bool,
    content: Vec<&'a ContentItem>,
    internal_chat_message_metadata_passthrough: Option<&'a InternalChatMessageMetadataPassthrough>,
}

pub(crate) struct TaskInputCheckpoint {
    pub(crate) items: Vec<ResponseItem>,
    pub(crate) retained_images: usize,
    pub(crate) omitted_images: usize,
    pub(super) omitted_image_locations: std::collections::BTreeSet<(usize, usize)>,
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
    items: &[ResponseItem],
) -> Vec<ResponseItem> {
    filter_compaction_startup_envelopes(project_compaction_context(items))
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
                content.retain(|part| !is_startup_contextual_user_fragment(part));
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

// task_compaction_items already resolved trusted task-state fragments. Preserve
// its indexes, including positions occupied by tools and recovery sidecars.
fn collect_user_messages(items: &[ResponseItem]) -> Vec<CompactedUserMessage<'_>> {
    items
        .iter()
        .enumerate()
        .filter_map(|(source_index, item)| {
            let ResponseItem::Message {
                id,
                role,
                content,
                internal_chat_message_metadata_passthrough,
                ..
            } = item
            else {
                return None;
            };
            if role != "user"
                || is_compaction_text_bookkeeping_item(item)
                || image_omission_count(item).is_some()
            {
                return None;
            }
            // Path/number wrappers are part of the image's model-visible source identity.
            let content = content
                .iter()
                .filter(|part| {
                    matches!(part, ContentItem::InputText { .. } | ContentItem::InputImage { .. })
                })
                .collect();
            Some(CompactedUserMessage {
                source_index,
                source_item_id: id.as_ref(),
                is_request: codex_context_fragments::is_user_turn_boundary(item),
                content,
                internal_chat_message_metadata_passthrough:
                    internal_chat_message_metadata_passthrough.as_ref(),
            })
        })
        .collect()
}

/// Progress after a follow-up must not displace the answer it refers to.
fn assistant_handoffs(items: &[ResponseItem]) -> [Option<usize>; 2] {
    let latest = items.iter().rposition(
        |item| matches!(item, ResponseItem::Message { role, .. } if role == "assistant"),
    );
    let anchor = latest.and_then(|index| {
        if matches!(items[index], ResponseItem::Message { phase: Some(MessagePhase::FinalAnswer), .. }) {
            return None;
        }
        let request = items.iter().rposition(|item| {
            matches!(item, ResponseItem::Message { .. })
                && codex_context_fragments::is_user_turn_boundary(item)
        })?;
        items[..request].iter().rposition(|item| {
            matches!(item, ResponseItem::Message { role, phase, .. }
                if role == "assistant" && !matches!(phase, Some(MessagePhase::Commentary)))
        }).filter(|&answer| answer != index)
    });
    [latest, anchor]
}

// These items cross consumed boundaries and bypass the ordinary message budgets.
// Interruption markers also survive in the unread tail, but are archived once consumed.
fn is_verbatim_task_input(item: &ResponseItem) -> bool {
    crate::session::is_unified_exec_resume_invalidation(item)
        || codex_rollout::is_rollout_reconstruction_notice(item)
        || crate::stable_context::is_unsettled_tool_recovery_notice(item)
        || codex_conversation::user_decision::AcceptedUserDecision::is_native_snapshot(item)
}

/// Generated sidecars are context, not a new user turn.
pub(crate) fn compaction_context_message(text: String) -> ResponseItem {
    crate::context_manager::updates::trusted_text_message("user", [text])
}

/// Preserve actual requests, their assistant handoffs and the unconsumed tail.
/// A model-generated boundary means input was observed, not completion.
pub(crate) fn task_compaction_items(items: &[ResponseItem]) -> Vec<ResponseItem> {
    let tail_start = compaction_tail_start(items);
    let tail_dependencies = compaction_tail_dependencies(items, tail_start);
    let handoffs = assistant_handoffs(items);
    // Each resume appends its own notice, and the newest lists the latest handles.
    let latest_invalidation = items.iter()
        .rposition(crate::session::is_unified_exec_resume_invalidation);
    let mut retained = strip_compaction_startup_envelopes(
        &crate::context_manager::current_turn_advice_items(items)
            .filter(|(index, item)| {
                Some(*index) == latest_invalidation
                    || !crate::session::is_unified_exec_resume_invalidation(item)
            })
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
                    || is_verbatim_task_input(item)
                    || handoffs.contains(&Some(*index))
                    || matches!(item, ResponseItem::Message { role, .. } if role == "user")
            })
            .map(|(_, item)| item.clone())
            .collect::<Vec<_>>(),
    );
    retained.retain_mut(|item| {
        let trusted = is_trusted_stable_context_item(item);
        if let ResponseItem::Message { content, .. } = item {
            content.retain(|part| {
                !(trusted
                    && matches!(part, ContentItem::InputText { text }
                if text.starts_with(COMPACTION_PLAN_OPEN)
                    || super::stored_keys::is_context_text(text)
                    // Stripped startup envelopes include the AGENTS.md body these diffs apply to.
                    || crate::context::world_state::AgentsMdState::is_update_text(text)
                    || crate::context::world_state::NestedAgentsMdState::is_delivery_text(text)
                    || is_artifact_pin_text(text)))
            });
            return !content.is_empty();
        }
        true
    });
    retained
}

pub(crate) fn insert_compaction_initial_context(
    mut compacted_history: Vec<ResponseItem>,
    mut initial_context: Vec<ResponseItem>,
) -> Vec<ResponseItem> {
    // A new owner snapshot supersedes earlier inventories, including an empty
    // snapshot. Never retain a stale running observation beside the new one.
    compacted_history
        .retain(|item| !crate::unified_exec::process_inventory::is_process_inventory(item));
    initial_context.extend(compacted_history);
    initial_context
}

/// Earlier pin sidecars are superseded: each compaction rebuilds one current pin set from
/// every reference in the source history, including references inside earlier pin sets.
fn is_artifact_pin_text(text: &str) -> bool {
    text.starts_with('{')
        && text.contains("\"tool_history_artifact_pins\"")
        && serde_json::from_str::<serde_json::Value>(text)
            .is_ok_and(|value| value["kind"] == "tool_history_artifact_pins")
}

// The archive and its /items selectors must count exactly the same sources.
pub(super) fn is_recovery_message(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { .. } | ResponseItem::AgentMessage { .. })
}

pub(super) fn build_task_input_checkpoint_with_details(
    unresolved: &[ResponseItem],
    source_sidecar_required: bool,
) -> TaskInputCheckpoint {
    // Recovery stores only messages. Compute its indexes from the same input
    // before tool calls are filtered, rather than treating source indexes as
    // positions in the compact recovery array.
    let mut recovery_count = 0usize;
    let recovery_indexes = unresolved
        .iter()
        .map(|item| {
            let index = recovery_count;
            recovery_count += usize::from(is_recovery_message(item));
            index
        })
        .collect::<Vec<_>>();
    let messages = collect_user_messages(unresolved);
    let mut indexed_items = Vec::new();
    let (retained_images, omitted) = append_bounded_user_messages(&mut indexed_items, &messages);
    let omitted_images = omitted.len();
    let omitted_image_locations = omitted.into_iter()
        .map(|(source, ordinal)| (recovery_indexes[source], ordinal)).collect();
    append_bounded_agent_messages(&mut indexed_items, unresolved);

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
            .filter(|(_, item)| is_verbatim_task_input(item) || is_interruption_boundary(item))
            // Keep developer boundaries and native provenance intact. Receipt
            // projection still controls which metadata reaches the model.
            .map(|(index, item)| (index, item.clone())),
    );
    // Spend the existing assistant budget newest first. The earlier answer
    // gets only the remainder, with exact recovery even when nothing fits.
    let mut remaining = COMPACT_TASK_STATE_MAX_TOKENS;
    for (source_index, item) in unresolved.iter().enumerate().rev() {
        let ResponseItem::Message { role, content, .. } = item else { continue };
        if role != "assistant" {
            continue;
        }
        let Some(text) = content_items_to_text(content) else { continue };
        let bounded = truncate_text_to_token_ceiling(&text, remaining);
        // A truncated handoff used the budget even if its marker rounded down.
        remaining = remaining.saturating_sub(approx_token_count(&text));
        let mut retained = item.clone();
        if bounded != text
            && let ResponseItem::Message { content, .. } = &mut retained
        {
            *content = vec![ContentItem::OutputText {
                text: bounded.clone(),
            }];
        }
        if !bounded.is_empty() {
            indexed_items.push((source_index, retained));
        }
        if bounded != text {
            new_receipts.push((
                source_index,
                compaction_text_omission_receipt(
                    "assistant",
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
    for message in &messages {
        let source_index = message.source_index;
        let original_tokens = compacted_user_message_text_tokens(message);
        let retained_tokens = retained_tokens_by_index
            .get(&source_index)
            .copied()
            .unwrap_or(0);
        if retained_tokens < original_tokens {
            new_receipts.push((
                source_index,
                compaction_text_omission_receipt(
                    "user",
                    message.source_item_id.map(ToString::to_string),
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
        source_sidecar_required || omitted_images > 0,
        &mut indexed_items,
    );
    let pairs = crate::tool_occurrence::pairs(unresolved);
    let ambiguous_calls = ambiguous_compaction_calls(unresolved, &pairs, 0);
    for (source_index, item) in unresolved.iter().enumerate() {
        let Some((_, call, _)) = crate::tool_occurrence::identity(item) else {
            continue;
        };
        // Preserve orphan results too; only calls need a corresponding output.
        if !call || pairs[source_index].is_some() || ambiguous_calls.contains(&source_index) {
            indexed_items.push((source_index, item.clone()));
        }
    }
    indexed_items.sort_by_key(|(index, _)| *index);
    let mut items = indexed_items.into_iter().map(|(_, item)| item).collect::<Vec<_>>();
    let total_omitted_images =
        inherited_image_omission_count(unresolved).saturating_add(omitted_images);
    if total_omitted_images > 0 {
        items.push(compaction_context_message(
            compaction_image_omission_marker(total_omitted_images),
        ));
    }
    TaskInputCheckpoint {
        items,
        retained_images,
        omitted_images,
        omitted_image_locations,
        omitted_text,
        overflow_omissions,
    }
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
