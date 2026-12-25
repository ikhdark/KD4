use std::collections::HashSet;
use std::sync::Arc;
use codex_context_fragments::ModelContextBudget;
use codex_context_fragments::RenderedContextFragment;
use codex_hooks::hook_output_fits_inline;
use codex_protocol::items::HookPromptFragment;
use codex_protocol::items::build_hook_prompt_message;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;
use serde_json::Value;
use crate::context::ContextualUserFragment;
use crate::context::HookAdditionalContext;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

const STARTUP_CONTEXT_ITEM_ID_BASE: &str = "msg_startup_context";
const STARTUP_CONTEXT_ITEM_ID_PREFIX: &str = "msg_startup_context_";
const HOOK_FRAGMENTS_OMITTED: &str =
    "whole hook fragment(s) due to the context budget; no partial instructions were admitted. ";
const RECOVER_BEFORE_ACTING: &str =
    "Recover the exact source before acting on it; preserve its original role/authority.";
const RECOVERY_LOCATOR_TOO_LARGE: &str =
    "Recovery locator exceeds the control limit; context remains unresolved.";
const HOOK_CONTEXT_UNRECOVERED: &str = "Recovery unavailable; the missing context remains unresolved.";

pub(crate) async fn record_additional_contexts(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    additional_contexts: Vec<String>,
) -> std::io::Result<()> {
    let developer_messages =
        prepare_additional_context_items(sess, turn_context, additional_contexts).await;
    if developer_messages.is_empty() {
        return Ok(());
    }

    sess.record_conversation_items_ordered(turn_context, developer_messages.as_slice())
        .await
}

pub(super) async fn record_session_start_additional_contexts(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    additional_contexts: Vec<String>,
) -> std::io::Result<()> {
    // The startup hook aggregate is one source. Its latest contribution, not
    // every developer message ever delivered, is the effective value.
    let candidates = additional_contexts
        .into_iter()
        .enumerate()
        .map(|(index, text)| {
            let mut item = ContextualUserFragment::into(HookAdditionalContext::new(text));
            if let ResponseItem::Message { id, .. } = &mut item {
                *id = Some(codex_protocol::ResponseItemId::with_suffix(
                    STARTUP_CONTEXT_ITEM_ID_BASE,
                    index,
                ));
            }
            item
        })
        .collect();
    let candidates = sess.dedupe_existing_developer_contexts(candidates).await;
    let contexts = candidates
        .iter()
        .filter_map(single_developer_input_text)
        .map(str::to_owned)
        .collect();
    let mut developer_messages =
        prepare_additional_context_items(sess, turn_context, contexts).await;
    let mut sources = candidates.iter();
    for item in &mut developer_messages {
        // Whole-item admission can skip an oversized source and admit a later
        // one. Preserve attribution by matching its exact retained text, not
        // its position in the shortened list. Omission notices have no owner.
        let source = sources.find(|source| {
            single_developer_input_text(source) == single_developer_input_text(item)
        });
        if let (
            ResponseItem::Message { id, .. },
            Some(ResponseItem::Message { id: source_id, .. }),
        ) = (item, source)
        {
            *id = source_id.clone();
        }
    }
    if developer_messages.is_empty() {
        return Ok(());
    }
    sess.record_conversation_items_ordered(turn_context, developer_messages.as_slice())
        .await
}

pub(crate) fn dedupe_existing_developer_contexts(
    existing: &[ResponseItem],
    candidates: Vec<ResponseItem>,
) -> Vec<ResponseItem> {
    let mut latest_by_id = std::collections::HashMap::new();
    let mut latest_developer = None;
    let mut latest_legacy = None;
    for item in existing {
        if let ResponseItem::Message { role, id, .. } = item
            && role == "developer"
        {
            latest_developer = Some(item);
            if let Some(id) = id {
                latest_by_id.insert(id, item);
            }
            if id.as_ref().is_none_or(|id| !id.as_str().starts_with(STARTUP_CONTEXT_ITEM_ID_PREFIX)) {
                latest_legacy = Some(item);
            }
        }
    }

    let mut bodies = HashSet::new();
    let mut kept = Vec::with_capacity(candidates.len());
    for candidate in &candidates {
        let text = single_developer_input_text(candidate);
        let source = match candidate {
            ResponseItem::Message { id, .. } => id.as_ref(),
            _ => None,
        };
        let latest = source.map_or(latest_developer, |id| latest_by_id.get(id).copied())
            .or(latest_legacy);
        let keep = text.is_none_or(|text| {
            !bodies.contains(text)
                && !matches!(latest, Some(ResponseItem::Message { content, .. })
                    if content.iter().any(|part| matches!(part,
                        codex_protocol::models::ContentItem::InputText { text: existing }
                            if existing == text)))
        });
        kept.push(keep);
        if keep {
            bodies.extend(text);
            if let ResponseItem::Message { role, id, .. } = candidate
                && role == "developer"
            {
                latest_developer = Some(candidate);
                if let Some(id) = id {
                    latest_by_id.insert(id, candidate);
                }
            }
        }
    }
    candidates.into_iter().zip(kept).filter_map(|(item, keep)| keep.then_some(item)).collect()
}

fn single_developer_input_text(item: &ResponseItem) -> Option<&str> {
    let ResponseItem::Message { role, content, .. } = item else {
        return None;
    };
    if role != "developer" {
        return None;
    }
    match content.as_slice() {
        [codex_protocol::models::ContentItem::InputText { text }] => Some(text),
        _ => None,
    }
}

pub(crate) fn post_tool_rejection_context_items(rejections: Vec<String>) -> Vec<ResponseItem> {
    // The hook-supplied reason was separately admitted. Keep the fixed control
    // message visible even when there is no budget left for optional context:
    // the tool already ran and its side effects were not undone.
    rejections
        .into_iter()
        .map(|text| ContextualUserFragment::into(HookAdditionalContext::new(text)))
        .collect()
}

pub(crate) async fn prepare_additional_context_items(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    additional_contexts: Vec<String>,
) -> Vec<ResponseItem> {
    if additional_contexts.is_empty() {
        return Vec::new();
    }
    let (mut messages, omitted_contexts) = {
        let mut budget = turn_context.hook_context_budget.lock().await;
        additional_context_messages_with_budget(additional_contexts, &mut budget)
    };
    if !omitted_contexts.is_empty() {
        let omitted = omitted_contexts.len();
        let (notice, _) = retain_omitted_hook_source(
            sess,
            turn_context,
            "hook_additional_context",
            omitted,
            omitted_contexts
                .into_iter()
                .map(|(index, text)| {
                    serde_json::json!({"role": "developer", "text": text, "source_index": index})
                })
                .collect(),
        )
        .await;
        messages.push(ContextualUserFragment::into(RenderedContextFragment::new(
            "developer", notice,
        )));
    }
    messages
}

// Recovery controls are separate from optional hook bodies.
const HOOK_CONTEXT_CONTROL_BYTES: usize = 1024;

async fn retain_omitted_hook_source(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    source: &str,
    omitted: usize,
    items: Vec<Value>,
) -> (String, bool) {
    // Never hold the turn admission lock across artifact storage or event emission.
    let prefix = format!(
        "Omitted {omitted} {HOOK_FRAGMENTS_OMITTED}"
    );
    let items = Value::Array(items);
    let recovery = match sess.retain_context_source_ref(source, &items).await {
        Ok(recovery) => Ok(recovery),
        Err(error) => {
            tracing::warn!(target: "codex_core::hook_runtime", %error, source, "could not retain omitted hook context in session artifacts");
            // Do not retry the hook or lose the original when only the
            // session artifact store failed. The private spool is best effort
            // and short-lived, so use it only after durable retention fails.
            retain_hook_source_in_spool(sess, source, &items).await
        }
    };
    let (notice, recoverable) = match recovery {
        Ok(recovery) => {
            let notice = format!(
                "{prefix}{RECOVER_BEFORE_ACTING} Recovery: {recovery}"
            );
            if notice.len() <= HOOK_CONTEXT_CONTROL_BYTES {
                (notice, true)
            } else {
                (format!("{prefix}{RECOVERY_LOCATOR_TOO_LARGE}"), false)
            }
        }
        Err(error) => {
            tracing::warn!(target: "codex_core::hook_runtime", %error, source, "could not retain omitted hook context in the fallback spool");
            (format!("{prefix}{HOOK_CONTEXT_UNRECOVERED}"), false)
        }
    };
    sess.send_event(
        turn_context,
        EventMsg::Warning(WarningEvent {
            message: if recoverable {
                format!("{source}: omitted {omitted} hook fragment(s) from inline context; complete source retained.")
            } else {
                format!("{source}: omitted {omitted} hook fragment(s); could not deliver a recovery locator.")
            },
        }),
    )
    .await;
    (notice, recoverable)
}

async fn retain_hook_source_in_spool(
    sess: &Arc<Session>,
    source: &str,
    items: &Value,
) -> anyhow::Result<Value> {
    let exact = serde_json::to_vec(&serde_json::json!({
        "kind": "context_source",
        "source": source,
        "items": items,
    }))?;
    let path = codex_hooks::retain_hook_completion_output(sess.thread_id(), &exact).await?;
    Ok(serde_json::json!({
        "recovery_tool": "read_file",
        "path": path.display().to_string(),
        "retention": "temporary; recover now",
    }))
}

pub(super) async fn prepare_hook_feedback(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    source: &str,
    role: &str,
    text: Option<String>,
) -> Option<String> {
    Some(admit_hook_feedback(sess, turn_context, source, role, text?).await)
}

pub(super) async fn admit_hook_feedback(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    source: &str,
    role: &str,
    text: String,
) -> String {
    if hook_output_fits_inline(&text)
        && turn_context.hook_context_budget.lock().await.try_take(&text)
    {
        return text;
    }
    retain_omitted_hook_source(
        sess,
        turn_context,
        source,
        1,
        vec![serde_json::json!({"role": role, "text": text})],
    )
    .await
    .0
}

pub(super) async fn admit_stop_hook_fragments(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    fragments: Vec<HookPromptFragment>,
) -> Result<Vec<HookPromptFragment>, ()> {
    let mut admitted = Vec::new();
    let mut omitted = Vec::new();
    let mut notice_anchor = None;
    {
        let mut budget = turn_context.hook_context_budget.lock().await;
        for (source_index, fragment) in fragments.into_iter().enumerate() {
            if fragment.text.trim().is_empty() {
                continue;
            }
            if hook_output_fits_inline(&fragment.text)
                && let Some(ResponseItem::Message { content, .. }) =
                    build_hook_prompt_message(std::slice::from_ref(&fragment))
                && let [ContentItem::InputText { text }] = content.as_slice()
                && budget.try_take(text)
            {
                admitted.push(fragment);
            } else {
                notice_anchor.get_or_insert_with(|| (admitted.len(), fragment.hook_run_id.clone()));
                omitted.push((source_index, fragment));
            }
        }
    }
    if let Some((index, hook_run_id)) = notice_anchor {
        let (notice, recoverable) = retain_omitted_hook_source(
            sess,
            turn_context,
            "stop_hook_feedback",
            omitted.len(),
            omitted
                .into_iter()
                .map(|(index, fragment)| serde_json::json!({
                    "role": "user", "hook_run_id": fragment.hook_run_id, "text": fragment.text,
                    "source_index": index,
                }))
                .collect(),
        )
        .await;
        if !recoverable {
            return Err(());
        }
        // The notice occupies the first omitted position. The artifact carries
        // the original attribution for every omitted fragment.
        admitted.insert(index, HookPromptFragment::from_single_hook(notice, hook_run_id));
    }
    Ok(admitted)
}

fn additional_context_messages_with_budget(
    additional_contexts: Vec<String>,
    budget: &mut ModelContextBudget,
) -> (Vec<ResponseItem>, Vec<(usize, String)>) {
    let mut omitted = Vec::new();
    let messages = additional_contexts
        .into_iter()
        .enumerate()
        .filter_map(|(index, source)| {
            let within_fragment_budget = hook_output_fits_inline(&source);
            let text = HookAdditionalContext::new(source).render();
            if !within_fragment_budget || !budget.try_take(&text) {
                omitted.push((index, text));
                return None;
            }
            Some(ContextualUserFragment::into(RenderedContextFragment::new(
                "developer",
                text,
            )))
        })
        .collect::<Vec<_>>();
    (messages, omitted)
}
