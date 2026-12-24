//! Compare checkpoint-prefix occurrences with the logical input, before any
//! incremental transport encoding. Only the attempt owner can confirm dispatch.
use codex_protocol::models::ResponseItem;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use super::Session;
use codex_protocol::protocol::RolloutItem;

pub(super) struct Installed {
    operation: String,
    items: Arc<[ResponseItem]>,
    sent: Option<Arc<std::sync::atomic::AtomicBool>>,
}

#[derive(Default)]
struct Latest(Mutex<Option<Arc<Installed>>>);

fn operation(items: &[ResponseItem]) -> Option<String> {
    items.iter().rev().find_map(crate::compact::provenance::provenance).map(|p| p.operation_id)
}

pub(in crate::session) fn install(session: &Session, items: &[ResponseItem], restored: bool) {
    let latest = session.services.session_extension_data.get_or_init(Latest::default);
    let installed = operation(items).map(|operation| {
        // Reconstruction omits ContextReplay. Earlier sends remain unknown.
        let sent = (!restored).then(|| Arc::new(std::sync::atomic::AtomicBool::new(false)));
        Arc::new(Installed { operation, items: items.into(), sent })
    });
    *latest.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = installed;
}

pub(in crate::session) fn restore(session: &Session, history: &[ResponseItem], records: &[RolloutItem]) {
    let Some(id) = operation(history) else { return install(session, &[], true); };
    let items = records.iter().rev().find_map(|record| match record {
        RolloutItem::Compacted(checkpoint) if operation(&checkpoint.replacement_history).as_ref() == Some(&id)
            => Some(checkpoint.replacement_history.as_slice()),
        _ => None,
    });
    install(session, items.unwrap_or_default(), true);
}

pub(super) fn pending(session: &Session) -> Option<Arc<Installed>> {
    session.services.session_extension_data.get::<Latest>()?.0.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

pub(super) fn election(session: &Session, history: &[ResponseItem]) -> Option<Arc<std::sync::atomic::AtomicBool>> {
    let installed = pending(session)?;
    if operation(history)? != installed.operation { return None; }
    installed.sent.clone()
}

fn category(item: &ResponseItem) -> &'static str {
    if let Some((_, call, _)) = crate::tool_occurrence::identity(item) {
        return if call { "call" } else { "receipt" };
    }
    match item {
        ResponseItem::Compaction { .. } => "summary",
        ResponseItem::AgentMessage { .. } => "agent",
        item if crate::unified_exec::process_inventory::is_process_inventory(item) => "process",
        ResponseItem::Message { role, .. } if role == "developer" || role == "system" => "instruction",
        ResponseItem::Message { role, .. } if role == "user" => "user_or_steering",
        _ => "other",
    }
}

fn fingerprint(item: &ResponseItem) -> Option<String> {
    let mut bytes = Vec::new();
    item.serialize_without_internal_chat_message_metadata_passthrough(
        &mut serde_json::Serializer::new(&mut bytes),
    ).ok()?;
    Some(crate::tool_history::sha256(&bytes))
}

fn policy(item: &ResponseItem) -> Option<bool> {
    use crate::context::{ContextualUserFragment, MultiAgentModeInstructions};
    use codex_protocol::models::ContentItem;
    if let ResponseItem::Message { role, content, .. } = item
        && role == "developer" && crate::stable_context::is_trusted_stable_context_item(item)
        && let [ContentItem::InputText { text }] = content.as_slice()
        && MultiAgentModeInstructions::matches_text(text)
    {
        return Some(*text == MultiAgentModeInstructions.render());
    }
    None
}

pub(super) fn measure<'a>(
    history: &[ResponseItem],
    tools: &crate::tool_history::ToolHistoryState,
    installed: Option<&Installed>,
    logical: Vec<ResponseItem>,
    history_positions: impl Iterator<Item = (usize, &'a ResponseItem)>,
) -> Option<serde_json::Value> {
    let boundary = history.iter().rev().find_map(crate::compact::provenance::provenance)?;
    let Some(checkpoint) = installed.filter(|c| c.operation == boundary.operation_id) else {
        return Some(serde_json::json!({"operation_id":boundary.operation_id,"extent":"unknown"}));
    };
    let prefix = checkpoint.items.as_ref();
    let hashes = prefix.iter().map(fingerprint).collect::<Option<Vec<_>>>()?;
    let mut positions: HashMap<String, VecDeque<usize>> = HashMap::new();
    let mut matched = Vec::with_capacity(prefix.len());
    let mut rewrites = HashMap::new();
    let mut policies = Vec::new();
    let mut notices = Vec::new();
    for (index, source) in history_positions {
        let digest = fingerprint(logical.get(index)?)?;
        if policy(source) == Some(true) && policy(&logical[index]) == Some(true) {
            policies.push((index, digest.clone()));
        }
        if crate::session::is_unified_exec_resume_invalidation(source)
            && crate::session::is_unified_exec_resume_invalidation(&logical[index])
        {
            notices.push((index, digest.clone()));
        }
        let original = fingerprint(source)?;
        if original != digest {
            rewrites.insert(index, digest);
        }
        positions.entry(original).or_default().push_back(index);
    }
    // Retirement records in the suffix can project earlier results. Match
    // by unique typed occurrence, then require the actual projected digest.
    let projection = tools.apply_checkpoint_pins(&Arc::from(history));
    let mut pins = HashMap::new();
    let reused = crate::tool_occurrence::reused_call_ids(history);
    for item in projection.iter() {
        if let Some(key) = crate::tool_occurrence::identity(item)
            && !reused.contains(key.2)
        {
            pins.entry(key).and_modify(|prior| *prior = None).or_insert(Some(item));
        }
    }
    let mut missing = Vec::new();
    let mut projected = Vec::new();
    let mut categories = Vec::new();
    for (index, hash) in hashes.iter().enumerate() {
        categories.push(category(&prefix[index]));
        let mut position = positions.get_mut(hash.as_str()).and_then(VecDeque::pop_front);
        if let Some(index_in_request) = position
            && let Some(digest) = rewrites.get(&index_in_request)
        {
            projected.push(serde_json::json!({"index":index, "logical_index":index_in_request,
                "projection_sha256":digest, "request_override":true}));
        }
        if position.is_none() {
            let item = &prefix[index];
            let image = codex_conversation::context_manager::restored_user_image_projection(item);
            let pin = crate::tool_occurrence::identity(item)
                .and_then(|key| pins.get(&key).copied().flatten());
            if let Some(alternate) = image.as_ref().or(pin) {
                let digest = fingerprint(alternate)?;
                position = positions.get_mut(digest.as_str()).and_then(VecDeque::pop_front);
                if let Some(logical_index) = position {
                    projected.push(serde_json::json!({"index":index, "logical_index":logical_index,
                        "projection_sha256":rewrites.get(&logical_index).unwrap_or(&digest),
                        "request_override":rewrites.contains_key(&logical_index),
                        "image_omission":image.is_some(),
                        "recovery_pin":pin.is_some()}));
                }
            }
        }
        if position.is_none() {
            let source = &prefix[index];
            let replacement = if policy(source) == Some(false)
                && let [current] = policies.as_slice()
            {
                Some(("updated_multi_agent_policy", current))
            } else if checkpoint.sent.is_none()
                && crate::unified_exec::process_inventory::is_process_inventory(source)
                && !history.iter().any(crate::unified_exec::process_inventory::is_process_inventory)
                && let [notice] = notices.as_slice()
            {
                Some(("resume_process_invalidation", notice))
            } else {
                None
            };
            if let Some((reason, (logical_index, digest))) = replacement {
                missing.push(serde_json::json!({"index":index, "sha256":hash, "coverage":"superseded",
                    "reason":reason, "replacement_logical_index":logical_index, "replacement_sha256":digest}));
            } else {
                missing.push(serde_json::json!({"index":index, "sha256":hash, "coverage":"unknown"}));
            }
        }
        matched.push(position);
    }
    let pairs = crate::tool_occurrence::pairs(prefix);
    let logical_pairs = crate::tool_occurrence::pairs(&logical);
    let mut synthetic = Vec::new();
    let mut unpaired = Vec::new();
    let mut paired = 0;
    let mut preserved = 0;
    for (index, call) in pairs.iter().enumerate() {
        if call.is_none() && crate::tool_occurrence::identity(&prefix[index]).is_some() {
            unpaired.push(index);
        }
        if let Some(call) = call.filter(|&call| call < index) {
            paired += 1;
            if crate::tool_occurrence::is_missing_result(&prefix[index]) {
                // Rejected client searches and synthetic repairs can be
                // byte-identical. Do not infer origin from the empty payload.
                if matches!(&prefix[index], ResponseItem::ToolSearchOutput { .. }) {
                    unpaired.push(index);
                } else {
                    synthetic.push(index);
                }
            } else if matches!((matched[call], matched[index]), (Some(a), Some(b))
                if a < b && logical_pairs[a] == Some(b) && !crate::tool_occurrence::is_missing_result(&logical[b])) {
                preserved += 1;
            }
        }
    }
    Some(serde_json::json!({
        "operation_id":boundary.operation_id,
        "lineage_complete":boundary.lineage_complete,
        "incomplete_history":boundary.incomplete_history,
        "basis":"installed replacement history vs logical history positions; dispatch does not imply acceptance",
        "categories":categories, "projected":projected, "synthetic_outputs":synthetic,
        "ambiguous_or_unpaired":unpaired,
        "logical_indices":matched, "unmatched":missing,
        "tool_pairs":paired, "ordered_tool_pairs":preserved,
    }))
}
