//! Durable recovery of exact compaction sources, tool outputs and checklist state.

use super::history::COMPACT_TEXT_RECEIPT_MAX_TOKENS;
use super::history::TaskInputCheckpoint;
use super::history::bind_omission_receipts_to_recovery;
use super::history::build_task_input_checkpoint_with_details;
use super::history::compaction_context_message;
use super::history::compaction_output_call_id;
use super::history::consumed_source_items;
use super::history::new_omission_receipt_ids;
use super::history::omission_receipt_envelope_tokens;
use super::history::task_compaction_items;
use crate::session::session::Session;
use crate::tools::command_output_artifact::CanonicalOutputArtifact;
use crate::tools::command_output_artifact::create_canonical_output_artifact;
use codex_prompts::COMPACT_TASK_STATE_MAX_TOKENS;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ResponseItem;
use codex_tools::CanonicalToolResult;
use codex_utils_output_truncation::approx_token_count;

pub(crate) async fn prepare_remote_task_input_checkpoint(
    sess: &Session,
    source_items: &[ResponseItem],
    untrimmed_items: &[ResponseItem],
) -> CodexResult<TaskInputCheckpoint> {
    // Unlike the opaque provider output, these canonical observations can
    // be retrieved exactly. Previous remote windows already own their source
    // archives; don't treat their retained handoffs as newly consumed work.
    let window_start = untrimmed_items
        .iter()
        .rposition(|item| matches!(
            item,
            ResponseItem::Compaction { .. }
        ))
        .map_or(0, |index| index + 1);
    let observations = consumed_source_items(&untrimmed_items[window_start..])
        .into_iter()
        .filter(|item| {
            matches!(item, ResponseItem::Message { role, .. } if role == "assistant")
                || compaction_output_call_id(item).is_some()
        })
        .collect::<Vec<_>>();
    let task_items = task_compaction_items(source_items);
    let mut retained =
        build_task_input_checkpoint_with_details(&task_items, !observations.is_empty());
    retain_unknown_tool_outcomes(&untrimmed_items[window_start..], &mut retained.items);
    bound_compaction_tool_outputs(sess, &mut retained.items).await?;
    let omission_receipt_ids = new_omission_receipt_ids(&retained.items, source_items);
    let needs_source_recovery = retained.needs_source_recovery();
    if !needs_source_recovery && observations.is_empty() {
        return Ok(retained);
    }
    let task_items = if needs_source_recovery {
        task_items
    } else {
        Vec::new()
    };
    let overflow_omissions = std::mem::take(&mut retained.overflow_omissions);
    let canonical = tokio::task::spawn_blocking(move || {
        compaction_text_recovery_with_source(task_items, &observations, overflow_omissions)
    })
    .await
    .map_err(|error| CodexErr::Fatal(format!(
        "Compaction source retention failed; original history was retained: {error}"
    )))?;
    let sidecar = persist_compaction_recovery(sess, canonical).await?;
    install_text_recovery_sidecar(&mut retained.items, sidecar, &omission_receipt_ids)?;
    Ok(retained)
}

// Keep this warning separate from tool pairs: projection normalizes away
// orphan outputs, and an opaque checkpoint need not mention missing results.
// Limit the display just like the replay inventory; never quote arguments.
fn retain_unknown_tool_outcomes(source: &[ResponseItem], retained: &mut Vec<ResponseItem>) {
    use codex_protocol::models::ContentItem;
    let pairs = crate::tool_occurrence::pairs(source);
    let mut operations = Vec::new();
    let mut count = 0usize;
    for (index, item) in source.iter().enumerate() {
        let Some((_, call, id)) = crate::tool_occurrence::history_identity(item) else {
            continue;
        };
        if matches!(item, ResponseItem::ToolSearchCall { execution, .. }
            | ResponseItem::ToolSearchOutput { execution, .. } if execution == "server")
        {
            continue;
        }
        let unknown = pairs[index].is_none() || crate::tool_occurrence::is_missing_result(item);
        if !unknown {
            continue;
        }
        count += 1;
        if operations.len() < 8 {
            operations.push(serde_json::json!({
                "call_id": id.chars().take(240).collect::<String>(),
                "source": if call { "unpaired_call" } else if pairs[index].is_none() {
                    "unpaired_output"
                } else { "missing_response" },
            }));
        }
    }
    if count == 0 {
        return;
    }
    let text = serde_json::json!({
        "kind": "compaction_unsettled_tools",
        "outcome_unknown": true,
        "retry_safe": false,
        "unresolved_count": count,
        "omitted_count": count - operations.len(),
        "operations": operations,
        "instruction": "Missing or ambiguous results do not establish execution, success or rollback. Check retained evidence and actual state before considering retry.",
    }).to_string();
    retained.push(ResponseItem::Message {
        id: Some(codex_protocol::ResponseItemId::new("msg_sctx_unsettled_tools")),
        role: "developer".into(),
        content: vec![ContentItem::InputText { text }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    });
}

pub(crate) async fn retained_plan_context(sess: &Session) -> CodexResult<Option<ResponseItem>> {
    use crate::context::ContextualUserFragment;
    use crate::context::InternalContextSource;
    use crate::context::InternalModelContextFragment;

    let Some((plan, lineage)) = sess.services.plan_store.snapshot_with_lineage().await else {
        return Ok(None);
    };
    let mut retained = serde_json::json!({
        "revision": crate::plan_store::plan_revision_with_lineage(Some(&plan), &lineage),
        "current_plan": plan,
        "step_ids": plan.plan.iter().map(|step| lineage.step_id(&step.step)).collect::<Vec<_>>(),
        "lineage": lineage.checklist_metadata(),
        "remaining_requirements": lineage.remaining_requirements(&plan),
        "pinned_requirements": lineage.pinned_requirements(),
        "obligations": lineage.obligation_summary(&plan),
    });
    let inventory = lineage.inventory();
    if !inventory.is_empty() {
        retained["inventory"] = serde_json::json!(inventory);
    }
    let serialized = serde_json::to_string(&retained)
        .map_err(|error| CodexErr::Fatal(format!("could not preserve compaction plan: {error}")))?;
    let mut body = String::from(
        "Stored checklist restored after compaction, not new instructions or proof of completion. \
Later update_plan results replace it. Original remaining requirements and pinned IDs, sources and states are retained separately from display rows. Summary rewrites never complete requirements; pins require explicit resolve or accepted user-authorized supersession.\n"
    );
    if approx_token_count(&serialized) <= COMPACT_TASK_STATE_MAX_TOKENS {
        body.push_str(&serialized);
    } else {
        let counts = lineage.obligation_summary(&plan);
        body.push_str(&serde_json::json!({
            "revision": retained["revision"],
            "unresolved_count": counts.unresolved.len(),
            "completed_count": counts.completed,
            "superseded_count": counts.superseded,
        }).to_string());
        let recovery = persist_compaction_recovery(
            sess,
            CanonicalToolResult::json(serde_json::json!({"items": [retained]})),
        )
        .await?;
        body.push_str(
            "\nChecklist excerpt is incomplete. Recover the complete checklist, pinned input and inventory at /items/0.\n",
        );
        body.push_str(&recovery);
    }
    let mut item = compaction_context_message(
        InternalModelContextFragment::new(
            InternalContextSource::from_static("compaction_plan"),
            body,
        )
        .render(),
    );
    crate::stable_context::mark_trusted_stable_context_item(&mut item);
    Ok(Some(item))
}

/// Unread outputs must survive compaction, but need not remain inline at an
/// unbounded size. Unlike consumed-output retirement, this never asserts that
/// the model observed the result or that uncertain effects were resolved.
/// Archive the exact item before changing its body, keeping its call identity
/// and success metadata.
pub(crate) async fn bound_compaction_tool_outputs(
    sess: &Session,
    items: &mut [ResponseItem],
) -> CodexResult<()> {
    use codex_protocol::models::FunctionCallOutputBody;
    use codex_protocol::models::FunctionCallOutputContentItem;

    const INLINE_OUTPUT_TOKENS: usize = 8_000;
    let mut outputs = items.iter().enumerate().filter_map(|(index, item)| {
        let output = match item {
            ResponseItem::FunctionCallOutput { output, .. }
            | ResponseItem::CustomToolCallOutput { output, .. } => output,
            _ => return None,
        };
        let tokens = match &output.body {
            FunctionCallOutputBody::Text(text) => approx_token_count(text),
            FunctionCallOutputBody::ContentItems(parts) => {
                parts.iter().filter_map(|part| match part {
                    FunctionCallOutputContentItem::InputText { text } => Some(approx_token_count(text)),
                    _ => None,
                }).fold(0usize, usize::saturating_add)
            }
        };
        Some((tokens, index))
    }).collect::<Vec<_>>();
    let mut total = outputs.iter().fold(0usize, |sum, (tokens, _)| sum.saturating_add(*tokens));
    let mut pinned = 0usize;
    outputs.sort_unstable_by(|left, right| right.cmp(left));
    for (tokens, index) in outputs {
        if total <= INLINE_OUTPUT_TOKENS {
            break;
        }
        // Tiny results are not worth replacing with a larger envelope.
        if tokens <= 1_024 {
            continue;
        }
        let recovery = persist_compaction_recovery(sess, CanonicalToolResult::json(
            serde_json::json!({"items": [&items[index]]}),
        )).await?;
        let pin = serde_json::json!({
            "kind": "compaction_unread_tool_output",
            "unresolved": true,
            "effects_state": "unknown",
            "outcome_unknown": true,
            "retry_safe": false,
            "instruction": "Unread tool result, NOT a summary or proof of success. The exact original response item is at /items/0. Recover only decision-relevant fields or text ranges before relying on an outcome or considering a retry; do not retrieve the whole item unless needed. Recovery success is not producer success. Cancellation is not rollback; preserve live-operation and effect uncertainty from the original result. Do not rerun its producer.",
            "recovery": serde_json::from_str::<serde_json::Value>(&recovery)
                .map_err(|error| CodexErr::Fatal(format!("invalid compaction recovery reference: {error}")))?,
        }).to_string();
        pinned += 1;
        total = total.saturating_sub(tokens).saturating_add(approx_token_count(&pin));
        match &mut items[index] {
            ResponseItem::FunctionCallOutput { output, .. }
            | ResponseItem::CustomToolCallOutput { output, .. } => {
                match &mut output.body {
                    FunctionCallOutputBody::Text(text) => *text = pin,
                    FunctionCallOutputBody::ContentItems(parts) => {
                        // Archive all parts, but replace only text. Images and
                        // opaque content retain their original order and bytes.
                        let mut pin = Some(pin);
                        parts.retain_mut(|part| match part {
                            FunctionCallOutputContentItem::InputText { text } => {
                                if let Some(pin) = pin.take() {
                                    *text = pin;
                                    true
                                } else {
                                    false
                                }
                            }
                            _ => true,
                        });
                    }
                }
            }
            _ => unreachable!("selected a textual tool output"),
        }
    }
    if pinned > 0 {
        tracing::info!(target: "codex_core::compact", pinned_tool_outputs = pinned,
            remaining_text_tokens = total, "retained tool results outside checkpoint");
    }
    Ok(())
}

pub(super) async fn persist_compaction_recovery(
    sess: &Session,
    canonical: CanonicalToolResult,
) -> CodexResult<String> {
    // Content-specific origins avoid both duplicate retry archives and keeping
    // unrelated archives alive through a shared synthetic call identity.
    let origin = format!("compaction-recovery:{}", canonical.sha256);
    if let Some(id) = sess
        .reusable_protected_tool_artifact(&origin, canonical.exact_bytes, &canonical.sha256)
        .await
    {
        let artifact = CanonicalOutputArtifact {
            id: Some(id.parse().map_err(|error| {
                CodexErr::Fatal(format!("invalid compaction recovery artifact identity: {error}"))
            })?),
            retained_bytes: canonical.exact_bytes,
            complete: true,
            unavailable_ranges: Vec::new(),
            error: None,
        };
        // A prior attempt can have registered this origin before its checkpoint.
        sess.flush_tool_history_persistence().await?;
        return compaction_text_recovery_sidecar(&canonical, &artifact).ok_or_else(|| {
            CodexErr::Fatal("Compaction recovery artifact has no identity".to_string())
        });
    }
    let codex_home = sess.codex_home().await;
    let artifact = create_canonical_output_artifact(
        codex_home.as_path(),
        &sess.thread_id().to_string(),
        &canonical,
    )
    .await;
    if !artifact.complete {
        return Err(CodexErr::Fatal(
            "Compaction could not preserve exact unresolved text; original history was retained."
                .to_string(),
        ));
    }
    let sidecar = compaction_text_recovery_sidecar(&canonical, &artifact).ok_or_else(|| {
        CodexErr::Fatal(
            "Compaction recovery artifact is unavailable; original history was retained."
                .to_string(),
        )
    })?;
    let artifact_id = artifact.artifact_id().ok_or_else(|| {
        CodexErr::Fatal("Compaction recovery artifact has no identity".to_string())
    })?;
    sess.try_register_tool_artifact_origin(
        artifact_id.clone(),
        origin,
        canonical.exact_bytes,
        canonical.sha256.clone(),
    )
    .await?;
    // The sidecar may become the only surviving reference. Persist its owner
    // before replacement history can retire the exact source text.
    sess.flush_tool_history_persistence().await?;
    Ok(sidecar)
}

fn compaction_text_recovery_with_source(
    items: Vec<ResponseItem>,
    summarized_items: &[ResponseItem],
    overflow_omissions: Vec<serde_json::Value>,
) -> CanonicalToolResult {
    let exact_items = items
        .into_iter()
        .filter(|item| {
            matches!(
                item,
                ResponseItem::Message { .. } | ResponseItem::AgentMessage { .. }
            )
        })
        .collect::<Vec<_>>();
    let mut value = serde_json::json!({
        "version": 1,
        "kind": "local_compaction_text_recovery",
        "instruction": "Recover exact unresolved text with read_tool_output and a json_pointer under /items; do not ask the user to repeat it.",
        "items": exact_items,
    });
    if !summarized_items.is_empty() {
        // Exclude private reasoning. Public assistant conclusions and tool
        // observations remain exact, including qualifications omitted by the
        // generated handoff. Existing /items selectors remain compatible.
        value["summarized_items"] = serde_json::json!(
            summarized_items
                .iter()
                .filter(|item| !matches!(item, ResponseItem::Reasoning { .. }))
                .collect::<Vec<_>>()
        );
        value["summary_is_lossless"] = false.into();
        value["instruction"] = "Source archive, not an open-work checklist. Summary omission is not resolution. Recover missing decision-relevant text with read_tool_output under /summarized_items or /items; do not repeat producers or recover irrelevant history.".into();
    }
    if !overflow_omissions.is_empty() {
        value["omissions"] = overflow_omissions.into();
    }
    CanonicalToolResult::json(value)
}

pub(super) fn install_text_recovery_sidecar(
    history: &mut Vec<ResponseItem>,
    sidecar: String,
    omission_receipt_ids: &std::collections::HashSet<codex_protocol::ResponseItemId>,
) -> CodexResult<()> {
    bind_omission_receipts_to_recovery(history, &sidecar, omission_receipt_ids);
    history.push(compaction_context_message(sidecar));
    if omission_receipt_envelope_tokens(history) > COMPACT_TEXT_RECEIPT_MAX_TOKENS {
        return Err(CodexErr::Fatal(
            "Bound compaction omission receipts exceed their envelope; original history was retained."
                .to_string(),
        ));
    }
    Ok(())
}

/// Canonical ToolOutputArtifactId display is a hyphenated UUID. Measure the
/// actual receipt shape before the ID is known, and verify again at installation.
pub(super) const COMPACTION_RECOVERY_ARTIFACT_ID_ENVELOPE: &str = "00000000-0000-0000-0000-000000000000";

pub(super) fn compaction_text_recovery_sidecar_token_reserve() -> usize {
    static RESERVE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *RESERVE.get_or_init(|| {
        [false, true]
            .into_iter()
            .map(|has_summarized_items| {
                approx_token_count(&compaction_text_recovery_sidecar_text(
                    COMPACTION_RECOVERY_ARTIFACT_ID_ENVELOPE,
                    &"0".repeat(64),
                    u64::MAX,
                    has_summarized_items,
                    /*has_omissions*/ true,
                ))
            })
            .max()
            .unwrap_or_else(|| unreachable!("compaction recovery always has a sidecar shape"))
    })
}

fn compaction_text_recovery_sidecar(
    canonical: &CanonicalToolResult,
    artifact: &CanonicalOutputArtifact,
) -> Option<String> {
    if !artifact.complete || !artifact.unavailable_ranges.is_empty() {
        return None;
    }
    let artifact_id = artifact.artifact_id()?;
    let has_field = |name: &str| {
        canonical
            .value
            .as_ref()
            .is_some_and(|value| value.get(name).is_some())
    };
    Some(compaction_text_recovery_sidecar_text(
        &artifact_id,
        &canonical.sha256,
        canonical.exact_bytes,
        has_field("summarized_items"),
        has_field("omissions"),
    ))
}

fn compaction_text_recovery_sidecar_text(
    artifact_id: &str,
    canonical_sha256: &str,
    canonical_bytes: u64,
    has_summarized_items: bool,
    has_omissions: bool,
) -> String {
    let mut value = serde_json::json!({
        "version": 1,
        "kind": "local_compaction_text_recovery",
        "artifact_id": artifact_id,
        "canonical_sha256": canonical_sha256,
        "canonical_bytes": canonical_bytes,
        "complete": true,
        "unavailable_ranges": [],
        "instruction": "Use read_tool_output with this artifact_id and json_pointer selectors under /items to recover exact omitted unresolved text; do not rerun work or ask the user to repeat it."
    });
    if has_summarized_items {
        value["summary_is_lossless"] = false.into();
        value["source_selector"] =
            serde_json::json!({"kind":"json_pointer", "pointer":"/summarized_items"});
        value["instruction"] = "Generated summary completeness is unverified; omission is not resolution. Exact consumed assistant/tool text survives under /summarized_items; task input under /items. Recover only missing decision-relevant details with read_tool_output, not producers or irrelevant history.".into();
    }
    if has_omissions {
        value["omission_selector"] =
            serde_json::json!({"kind":"json_pointer", "pointer":"/omissions"});
        value["omission_instruction"] = "Metadata for overflowed inline receipts only. For a matching record, read its recovery_selector using its artifact_id, or this artifact if null. An aggregate receipt is not an item selector.".into();
    }
    value.to_string()
}
