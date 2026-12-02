//! Selects and rebuilds bounded compaction history without performing I/O.
//!
//! Owns user/agent allocation, unresolved-call retention, summary message construction,
//! and omission receipts. The parent module retains model execution, durable recovery,
//! and installation of the replacement history.

use std::collections::HashSet;
use std::sync::Arc;

use super::COMPACT_TASK_STATE_MAX_TOKENS;
use super::InitialContextInjection;
use super::recovery::COMPACTION_RECOVERY_ARTIFACT_ID_ENVELOPE;
use super::recovery::compaction_text_recovery_sidecar_token_reserve;
use crate::context::is_legacy_compaction_warning_fragment;
use crate::context::is_startup_contextual_user_fragment;
use crate::stable_context::is_trusted_stable_context_item;
use crate::stable_context::project_compaction_context;
use codex_conversation::compact::compaction_summary_text;
use codex_protocol::ResponseItemId;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::ContentItem;
use codex_protocol::models::InternalChatMessageMetadataPassthrough;
use codex_protocol::models::ResponseItem;
use codex_utils_image::MAX_PROMPT_IMAGE_SOURCE_BYTES;
use codex_utils_output_truncation::approx_token_count;
use codex_utils_output_truncation::truncate_text_to_token_ceiling;
use codex_utils_string::TokenCountEstimate;
use serde::Serialize;

pub(crate) use codex_conversation::compact::is_compaction_summary_item;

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

const COMPACTION_SUMMARY_ITEM_ID_BASE: &str = "msg_compaction_summary";
const COMPACT_USER_MESSAGE_MAX_TOKENS: usize = 16_000;
const COMPACT_AGENT_MESSAGE_MAX_TOKENS: usize = 8_000;

const COMPACT_TEXT_OMISSION_MARKER: &str = "codex_local_compaction_text_omission";
pub(super) const COMPACT_TEXT_RECEIPT_MAX_TOKENS: usize = 1024;

#[derive(Debug, Serialize)]
struct CompactionTextOmissionReceiptV1 {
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

pub(crate) fn collect_user_messages(items: &[ResponseItem]) -> Vec<CompactedUserMessage<'_>> {
    collect_user_messages_with_indices(items)
        .into_iter()
        .map(|(_, message)| message)
        .collect()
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
                if is_compaction_summary_item(item)
                    || is_selected_skill_item(item)
                    || is_compaction_text_bookkeeping_item(item)
                    || image_omission_count(item).is_some()
                    || (item.turn_id().is_none()
                        && content.iter().any(is_legacy_compaction_warning_fragment)
                        && crate::event_mapping::is_contextual_user_message(item))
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

/// Omission receipts and recovery sidecars written by an earlier compaction.
/// They are bookkeeping, not user text: budgeting them as requests squeezes
/// real input, so every later compaction would cut the same message again and
/// emit another receipt, sidecar and artifact.
fn is_compaction_text_bookkeeping_item(item: &ResponseItem) -> bool {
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

pub(super) fn compaction_summary_items(items: &[ResponseItem]) -> Vec<ResponseItem> {
    // Expired advice is developer-only: it cannot change call pairing, model
    // boundaries, or summary identity. Select in the source index space before
    // cloning, then apply the history owner's exact advice-retention predicate.
    let end = compaction_tail_start(items);
    let pairs = crate::tool_occurrence::pairs(items);
    let ambiguous_calls = ambiguous_compaction_calls(items, &pairs, end);
    crate::context_manager::current_turn_advice_items(items)
        .filter(|(index, item)| {
            // A tail phase checkpoint still retires consumed outputs above it;
            // a pinned summarizer input applies it as sampling did.
            (*index < end
                || is_compaction_summary_item(item)
                || crate::tool_history::phase_checkpoint_ids(item).is_some())
                && !pairs[*index].is_some_and(|paired| *index < end && paired >= end)
                && !ambiguous_calls.contains(index)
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

fn append_bounded_agent_messages_with_indices(
    items: &[ResponseItem],
    max_tokens: usize,
) -> (Vec<ResponseItem>, Vec<usize>) {
    let mut selected = Vec::new();
    let mut selected_indices = Vec::new();
    let mut remaining = max_tokens;
    for (index, item) in items.iter().enumerate().rev() {
        let ResponseItem::AgentMessage {
            id,
            author,
            recipient,
            content,
            internal_chat_message_metadata_passthrough,
        } = item
        else {
            continue;
        };
        let mut bounded_content = Vec::new();
        for part in content {
            match part {
                AgentMessageInputContent::InputText { text }
                    if remaining > 0 && !text.is_empty() =>
                {
                    let tokens = approx_token_count(text);
                    let text = if tokens <= remaining {
                        remaining = remaining.saturating_sub(tokens);
                        text.clone()
                    } else {
                        let text = truncate_text_to_token_ceiling(text, remaining);
                        remaining = 0;
                        text
                    };
                    if !text.is_empty() {
                        bounded_content.push(AgentMessageInputContent::InputText { text });
                    }
                }
                AgentMessageInputContent::EncryptedContent { encrypted_content }
                    if remaining > 0 && !encrypted_content.is_empty() =>
                {
                    let tokens = approx_token_count(encrypted_content);
                    if tokens <= remaining {
                        remaining = remaining.saturating_sub(tokens);
                        bounded_content.push(AgentMessageInputContent::EncryptedContent {
                            encrypted_content: encrypted_content.clone(),
                        });
                    }
                }
                _ => {}
            }
        }
        if !bounded_content.is_empty() {
            selected_indices.push(index);
            selected.push(ResponseItem::AgentMessage {
                id: id.clone(),
                author: author.clone(),
                recipient: recipient.clone(),
                content: bounded_content,
                internal_chat_message_metadata_passthrough:
                    internal_chat_message_metadata_passthrough.clone(),
            });
        }
        if remaining == 0 {
            break;
        }
    }
    selected.reverse();
    selected_indices.reverse();
    (selected, selected_indices)
}

pub(super) fn is_compaction_model_generated_item(item: &ResponseItem) -> bool {
    match item {
        ResponseItem::Message { role, .. } => role == "assistant",
        ResponseItem::Reasoning { .. }
        | ResponseItem::FunctionCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::WebSearchCall { .. }
        | ResponseItem::ImageGenerationCall { .. }
        | ResponseItem::CustomToolCall { .. }
        | ResponseItem::LocalShellCall { .. }
        | ResponseItem::Compaction { .. }
        | ResponseItem::ContextCompaction { .. } => true,
        ResponseItem::CompactionTrigger { .. }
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
    let latest_summary = items.iter().rposition(is_compaction_summary_item);
    let mut retained = strip_compaction_startup_envelopes(
        crate::context_manager::current_turn_advice_items(items)
            .filter(|(index, item)| {
                *index >= tail_start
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
                    || Some(*index) == latest_summary
                    || is_selected_skill_item(item)
                    || codex_conversation::user_decision::AcceptedUserDecision::is_native_snapshot(item)
                    || (matches!(item, ResponseItem::Message { role, .. } if role == "user")
                        && !is_compaction_summary_item(item))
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
    // Older local checkpoints embedded their source locators in summary
    // messages. Keep those locators when a replacement drops the old summary.
    let mut history = Vec::with_capacity(retained.len());
    for mut item in retained {
        let mut sidecars = Vec::new();
        if is_compaction_summary_item(&item)
            && let ResponseItem::Message {
                id: Some(summary_id),
                content,
                ..
            } = &mut item
        {
            content.retain(|part| {
                if let ContentItem::InputText { text } = part
                    && text.starts_with('{')
                    && serde_json::from_str(text)
                        .is_ok_and(|value| is_source_recovery_sidecar(&value))
                {
                    let mut sidecar = compaction_context_message(text.clone());
                    if let ResponseItem::Message { id, .. } = &mut sidecar {
                        // The source selector is rebuilt independently for archival.
                        // Give the same legacy locator the same ID in both copies.
                        *id = Some(ResponseItemId::with_suffix(
                            "msg_sctx",
                            format_args!(
                                "legacy_compaction_recovery_{summary_id}_{}",
                                sidecars.len()
                            ),
                        ));
                    }
                    sidecars.push(sidecar);
                    return false;
                }
                true
            });
        }
        history.push(item);
        history.extend(sidecars);
    }
    history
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
        inherited_image_omission_count(&task_items).saturating_add(omitted_images);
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
                    || codex_rollout::is_rollout_reconstruction_notice(item)
                    || crate::stable_context::is_unsettled_tool_recovery_notice(item)
                    || is_selected_skill_item(item)
                    || codex_conversation::user_decision::AcceptedUserDecision::is_native_snapshot(
                        item,
                    )
            })
            // Provenance is retained verbatim in source order, outside the
            // model-visible text budget (history projection never sends it).
            .map(|(index, item)| (index, item.clone())),
    );
    let latest_assistant = unresolved.iter().rposition(
        |item| matches!(item, ResponseItem::Message { role, .. } if role == "assistant"),
    );
    let latest_summary = unresolved.iter().rposition(is_compaction_summary_item);
    for (source_index, item) in unresolved.iter().enumerate().filter(|(index, _)| {
        retain_handoff && (Some(*index) == latest_assistant || Some(*index) == latest_summary)
    }) {
        let ResponseItem::Message { role, content, .. } = item else {
            continue;
        };
        if role != "assistant" && !is_compaction_summary_item(item) {
            continue;
        }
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

enum OmissionReceiptCandidate<'a> {
    Inherited(&'a ResponseItem),
    New(CompactionTextOmissionReceiptV1, String),
}

fn bound_omission_receipt_tokens(text: &str) -> usize {
    // The native artifact ID is a canonical hyphenated UUID, whose JSON string
    // replaces the four-byte null. Estimate after that same-length substitution.
    TokenCountEstimate::from_byte_count(
        text.len() + COMPACTION_RECOVERY_ARTIFACT_ID_ENVELOPE.len() + 2 - "null".len(),
    )
    .tokens()
}

fn retain_omission_receipts(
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
                .expect("compaction omission receipt must serialize");
            (
                index,
                bound_omission_receipt_tokens(&text),
                OmissionReceiptCandidate::New(receipt, text),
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
                            .expect("recognized compaction bookkeeping must be valid JSON")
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
                            .expect("compaction omission receipt must serialize"),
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
        "instruction": "Recover exact text from the compaction recovery artifact.",
    })
    .to_string()
}

pub(super) fn omission_receipt_envelope_tokens(items: &[ResponseItem]) -> usize {
    items
        .iter()
        .filter(|item| is_compaction_text_bookkeeping_item(item))
        .map(response_item_text_tokens)
        .fold(0usize, usize::saturating_add)
}

fn compaction_text_omission_receipt(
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

fn compaction_summary_item(summary_text: String) -> ResponseItem {
    compaction_summary_item_with_artifact_pins(summary_text, None)
}

pub(super) fn compaction_summary_item_with_artifact_pins(
    summary_text: String,
    artifact_pin_payload: Option<String>,
) -> ResponseItem {
    let mut content = vec![ContentItem::InputText { text: summary_text }];
    if let Some(text) = artifact_pin_payload {
        content.push(ContentItem::InputText { text });
    }
    ResponseItem::Message {
        id: Some(ResponseItemId::new(COMPACTION_SUMMARY_ITEM_ID_BASE)),
        role: "user".to_string(),
        content,
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

pub(super) fn latest_summary_message(items: &[ResponseItem]) -> Option<&str> {
    items.iter().rev().find_map(compaction_summary_text)
}

/// The summarizer input (`compaction_summary_items`) ends at the latest
/// model-generated item. Without one after the summary, a new request would only
/// restate that unchanged summary: the later tail (user input, context updates,
/// retained agent reports, orphan results) is never summarized, and replacement
/// history is built from it the same way in either mode.
fn history_after_latest_summary_has_no_model_output(items: &[ResponseItem]) -> bool {
    let Some(summary_index) = items.iter().rposition(is_compaction_summary_item) else {
        return false;
    };
    !items[summary_index + 1..]
        .iter()
        .any(is_compaction_model_generated_item)
}

pub(super) fn can_reuse_previous_summary(items: &[ResponseItem]) -> bool {
    history_after_latest_summary_has_no_model_output(items)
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
    initial_context_injection: &InitialContextInjection,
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
    match initial_context_injection {
        InitialContextInjection::AtStart(_) => {
            initial_context.extend(compacted_history);
            initial_context
        }
    }
}

pub(crate) fn build_compacted_history(
    initial_context: Vec<ResponseItem>,
    user_messages: &[CompactedUserMessage<'_>],
    summary_text: &str,
) -> Vec<ResponseItem> {
    let initial_len = initial_context.len();
    let (mut history, _retained_image_count, omitted_image_count, selected_indices) =
        append_bounded_user_messages(
            initial_context,
            user_messages,
            COMPACT_USER_MESSAGE_MAX_TOKENS,
            MAX_RETAINED_USER_IMAGES,
            MAX_RETAINED_USER_IMAGE_BYTES,
        );

    let mut summary_text = if summary_text.is_empty() {
        "(no summary available)".to_string()
    } else {
        summary_text.to_string()
    };
    if omitted_image_count > 0 {
        summary_text.push_str("\n\n");
        summary_text.push_str(&compaction_image_omission_marker(omitted_image_count));
    }

    let mut selected = selected_indices
        .into_iter()
        .zip(&history[initial_len..])
        .peekable();
    let incomplete = user_messages.iter().enumerate().filter(|(index, original)| {
        let retained = if selected.peek().is_some_and(|(selected, _)| selected == index) {
            selected.next().map(|(_, item)| item)
        } else {
            None
        };
        let original_text = original.content.iter().filter_map(|&part| match part {
            ContentItem::InputText { text } => Some(text.as_str()), _ => None,
        });
        let selected_text = retained
            .into_iter().flat_map(|item| match item {
                ResponseItem::Message { content, .. } => content.as_slice(), _ => &[],
            }).filter_map(|part| match part {
                ContentItem::InputText { text } | ContentItem::OutputText { text } => Some(text.as_str()), _ => None,
            });
        !original_text.eq(selected_text)
    }).collect::<Vec<_>>();
    if !incomplete.is_empty() {
        // Bound the receipt independently of the historical message count.
        let selectors = incomplete.iter().take(16).map(|(index, message)| {
            serde_json::json!({"user_message_index": index, "response_item_id": message.source_item_id})
        }).collect::<Vec<_>>();
        summary_text.push_str(&format!("\n\n<legacy_user_text_omission incomplete_messages=\"{}\" selectors_shown=\"{}\">Earlier requirements are not superseded by omission. The active user-message text is incomplete. Recover exact originals from preceding user response_item records in this same rollout before relying on omitted wording. Indexes are zero-based within the pre-compaction user-message sequence; response item IDs, when present, are exact source search selectors: {}.</legacy_user_text_omission>", incomplete.len(), selectors.len(), serde_json::to_string(&selectors).unwrap_or_default()));
    }

    history.push(compaction_summary_item(summary_text));

    history
}

const USER_TEXT_ANCHOR_TOKENS: usize = 512;

struct UserImageGroup {
    parts: std::ops::Range<usize>,
    binding_tokens: usize,
    bytes: usize,
    retained: bool,
}

struct UserMessageCosts {
    text: usize,
    short_text: usize,
    images: Vec<UserImageGroup>,
}

impl UserMessageCosts {
    fn from_parts(content: &[&ContentItem]) -> Self {
        let mut images = Vec::new();
        let mut text: usize = 0;
        let mut short_text: usize = 0;
        let mut ordinary_start = 0;
        for (index, part) in content.iter().enumerate() {
            if let ContentItem::InputImage { image_url, .. } = part {
                let wrapped = has_compacted_image_binding(content, index);
                let start = index - usize::from(wrapped);
                let notice_index = index + 1 + usize::from(wrapped);
                let end = notice_index + usize::from(matches!(
                    content.get(notice_index),
                    Some(ContentItem::InputText { text })
                        if crate::image_preparation::is_image_preparation_notice(text)
                ));
                let mut binding_tokens: usize = 0;
                let mut bytes = image_url.len();
                for part in &content[start..end] {
                    if let ContentItem::InputText { text } = part {
                        binding_tokens = binding_tokens.saturating_add(approx_token_count(text));
                        bytes = bytes.saturating_add(text.len());
                    }
                }
                images.push(UserImageGroup {
                    parts: start..end,
                    binding_tokens,
                    bytes,
                    retained: false,
                });
            }
        }
        // Count unbound text only. Image metadata is charged separately, and
        // only once the whole group has passed all three retention limits.
        for boundary in images
            .iter()
            .map(|image| image.parts.clone())
            .chain(std::iter::once(content.len()..content.len()))
        {
            for part in &content[ordinary_start..boundary.start] {
                if let ContentItem::InputText { text: part } = part {
                    let cost = approx_token_count(part);
                    text = text.saturating_add(cost);
                    if cost <= USER_TEXT_ANCHOR_TOKENS {
                        short_text = short_text.saturating_add(cost);
                    }
                }
            }
            ordinary_start = boundary.end;
        }
        Self {
            text,
            short_text,
            images,
        }
    }
}

fn append_bounded_user_messages(
    mut history: Vec<ResponseItem>,
    user_messages: &[CompactedUserMessage<'_>],
    max_tokens: usize,
    max_images: usize,
    max_image_bytes: usize,
) -> (Vec<ResponseItem>, usize, usize, Vec<usize>) {
    let mut costs: Vec<_> = user_messages
        .iter()
        .map(|message| UserMessageCosts::from_parts(&message.content))
        .collect();
    let mut budgets = vec![0; costs.len()];
    let mut remaining = max_tokens;
    // Keep the original request and latest actual text request ahead of
    // the other anchors, as before. Wrapped image-only input cannot take
    // their place, and a literal unbound tag is still ordinary text.
    let mut anchors = max_tokens / 2;
    let first = costs.iter().position(|cost| cost.text > 0);
    let latest = costs.iter().rposition(|cost| cost.text > 0);
    let indices = costs.iter().enumerate();
    let anchor_order = first
        .into_iter()
        .chain(latest.filter(|latest| Some(*latest) != first))
        .chain(
            indices.clone()
                .filter(|(_, cost)| cost.text <= USER_TEXT_ANCHOR_TOKENS)
                .map(|(index, _)| index),
        )
        .chain(
            indices
                .filter(|(_, cost)| cost.text > USER_TEXT_ANCHOR_TOKENS)
                .map(|(index, _)| index),
        );
    for index in anchor_order {
        let budget = costs[index]
            .text
            .min(USER_TEXT_ANCHOR_TOKENS)
            .saturating_sub(budgets[index])
            .min(anchors);
        budgets[index] += budget;
        anchors -= budget;
        remaining -= budget;
    }
    for (index, cost) in costs.iter().enumerate().rev() {
        let extra = cost.short_text.saturating_sub(budgets[index]).min(remaining);
        budgets[index] += extra;
        remaining -= extra;
    }

    // Admit atomic image groups newest-message first, in each message's
    // source order. A rejected group never ties up text quota or image bytes.
    let mut retained_image_count = 0;
    let mut retained_image_bytes: usize = 0;
    let mut omitted_image_count = 0;
    for cost in costs.iter_mut().rev() {
        for image in &mut cost.images {
            let next_bytes = retained_image_bytes.saturating_add(image.bytes);
            if retained_image_count < max_images
                && next_bytes <= max_image_bytes
                && image.binding_tokens <= remaining
            {
                image.retained = true;
                retained_image_count += 1;
                retained_image_bytes = next_bytes;
                remaining -= image.binding_tokens;
            } else {
                omitted_image_count += 1;
            }
        }
    }
    for (index, cost) in costs.iter().enumerate().rev() {
        let extra = cost.text.saturating_sub(budgets[index]).min(remaining);
        budgets[index] += extra;
        remaining -= extra;
    }

    let mut selected_indices = Vec::new();
    for (index, message) in user_messages.iter().enumerate() {
        let cost = &costs[index];
        let mut groups = cost.images.iter().peekable();
        let mut part_index = 0;
        let mut remaining = budgets[index];
        let mut short_remaining = cost.short_text;
        let mut content = Vec::new();
        while let Some(&part) = message.content.get(part_index) {
            if groups.peek().is_some_and(|group| group.parts.start == part_index) {
                let image = groups.next().expect("peeked image group");
                if image.retained {
                    content.extend(message.content[image.parts.clone()].iter().map(|&part| part.clone()));
                }
                part_index = image.parts.end;
                continue;
            }
            part_index += 1;
            let ContentItem::InputText { text } = part else {
                continue;
            };
            if text.is_empty() || remaining == 0 {
                continue;
            }
            let tokens = approx_token_count(text);
            let allowance = if tokens <= USER_TEXT_ANCHOR_TOKENS {
                short_remaining = short_remaining.saturating_sub(tokens);
                remaining
            } else {
                remaining.saturating_sub(short_remaining)
            };
            if allowance == 0 {
                continue;
            }
            if tokens <= allowance {
                content.push(part.clone());
                remaining -= tokens;
            } else {
                let text = truncate_text_to_token_ceiling(text, allowance);
                if !text.is_empty() {
                    content.push(ContentItem::InputText { text });
                }
                remaining -= allowance;
            }
        }
        if !content.is_empty() {
            selected_indices.push(index);
            history.push(ResponseItem::Message {
                id: message.source_item_id.clone().map(ResponseItemId::from_server),
                role: "user".to_string(),
                content,
                phase: None,
                internal_chat_message_metadata_passthrough: message
                    .internal_chat_message_metadata_passthrough.clone(),
            });
        }
    }

    (history, retained_image_count, omitted_image_count, selected_indices)
}

fn has_compacted_image_binding(content: &[&ContentItem], index: usize) -> bool {
    use codex_protocol::models::is_image_close_tag_text;
    use codex_protocol::models::is_image_open_tag_text;
    use codex_protocol::models::is_local_image_open_tag_text;
    let Some(ContentItem::InputText { text: open }) =
        index.checked_sub(1).and_then(|index| content.get(index))
    else {
        return false;
    };
    let Some(ContentItem::InputText { text: close }) = content.get(index + 1) else {
        return false;
    };
    (is_local_image_open_tag_text(open) || is_image_open_tag_text(open))
        && is_image_close_tag_text(close)
}
