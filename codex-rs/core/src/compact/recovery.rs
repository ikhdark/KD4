//! Durable recovery of exact compaction sources, tool outputs and checklist state.

mod unsettled_tools;

use super::history::COMPACT_TEXT_RECEIPT_MAX_TOKENS;
use super::history::ObservationKind;
use super::history::TaskInputCheckpoint;
use super::history::bind_omission_receipts_to_recovery;
use super::history::build_task_input_checkpoint_with_details;
use super::history::compaction_context_message;
use super::history::is_recovery_message;
use super::history::new_omission_receipt_ids;
use super::history::omission_receipt_envelope_tokens;
use super::history::source_observations;
use super::history::index_archive;
use super::history::task_compaction_items;
use crate::session::session::Session;
use crate::session::tool_artifacts::ExactSourceError;
use codex_prompts::COMPACT_TASK_STATE_MAX_TOKENS;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ResponseItem;
use codex_tools::CanonicalToolResult;
use codex_utils_output_truncation::approx_token_count;

use self::unsettled_tools::UNSETTLED_TOOLS_ARCHIVE_FIELD;
use self::unsettled_tools::UnsettledTools;

pub(crate) const UNREAD_TOOL_OUTPUT_KIND: &str = "compaction_unread_tool_output";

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
    let observations = source_observations(untrimmed_items, window_start, source_items);
    let unsettled_tools = UnsettledTools::collect(&untrimmed_items[window_start..]);
    let unsettled_archive = unsettled_tools.archive();
    let has_unsettled_archive = unsettled_archive.is_some();
    let source_sidecar_required = !observations.is_empty() || has_unsettled_archive;
    let task_items = task_compaction_items(source_items);
    let mut retained =
        build_task_input_checkpoint_with_details(&task_items, source_sidecar_required);
    bound_compaction_tool_outputs(sess, &mut retained.items).await?;
    let needs_source_recovery = retained.needs_source_recovery();
    let recovery = if needs_source_recovery || source_sidecar_required {
        let task_items = if needs_source_recovery {
            task_items
        } else {
            Vec::new()
        };
        let overflow_omissions = std::mem::take(&mut retained.overflow_omissions);
        let omitted_images = std::mem::take(&mut retained.omitted_image_locations);
        let canonical = tokio::task::spawn_blocking(move || {
            compaction_text_recovery_with_source(
                task_items,
                &observations,
                &omitted_images,
                overflow_omissions,
                unsettled_archive,
            )
        })
        .await
        .map_err(|error| CodexErr::Fatal(format!(
            "Compaction source retention failed; original history was retained: {error}"
        )))?;
        Some(persist_compaction_recovery(sess, canonical).await?)
    } else {
        None
    };
    // Keep the locator on the verbatim notice: rollover may move the ordinary
    // recovery sidecar out of the inline receipt budget.
    let unsettled_artifact = recovery
        .as_ref()
        .filter(|_| has_unsettled_archive)
        .map(|sidecar| sidecar.artifact_id.as_str());
    retained.items.extend(unsettled_tools.notice(unsettled_artifact));
    if let Some(sidecar) = recovery {
        let omission_receipt_ids = new_omission_receipt_ids(&retained.items, source_items);
        install_text_recovery_sidecar(&mut retained.items, sidecar.text, &omission_receipt_ids)?;
    }
    Ok(retained)
}

const STORED_CHECKLIST: &str = "Your stored checklist, current until the next update_plan. pinned_requirements holds the user's inputs; they close with the last open item.\n";
const CHECKLIST_ELSEWHERE: &str = "\nToo long to show: the whole checklist, the user's inputs and the inventory are at /items/0.\n";
const OBLIGATIONS_ELSEWHERE: &str = concat!(
    "\nThese are the current steps. Too long to show: the user's inputs, the inventory and the requirements that no step names are at /items/0; ",
    "/items/0/obligations/unresolved lists every open ID.\n",
);
const UNREAD_RESULT: &str = "You have not seen this tool result. The full item is at /items/0; read what you need before relying on its outcome.";
const ARCHIVED_INPUT: &str = "Exact archived messages: json_pointer under /items.";
const ARCHIVE_SCOPE: &str = concat!(
    "This is a source archive, not a current work ledger. ",
    "Omission from the summary does not resolve a requirement. ",
    "Recover only missing details needed for current work; do not rerun producers or redo settled work.",
);
const ARCHIVED_SOURCE: &str = concat!(
    "Exact messages: /items. Look up /summary_by_turn/<turn_id>/<kind>/<occurrence> ",
    "(assistant, tool, interruption; 0 newest; empty turn_id if unknown) ",
    "or /summary_index/<source index>, then /summarized_items/<returned number>. ",
    "Unarchived positions have no entry.",
);
const OMITTED_MATERIAL: &str = concat!(
    "Use read_tool_output with this artifact_id and a json_pointer under /items for needed omitted material. ",
    "Do not rerun producers or ask the user to repeat input available here.",
);
const SUMMARIZED_ORIGINALS: &str =
    "Use read_tool_output with this artifact_id and targeted json_pointer selectors.";
const OMISSION_RECORDS: &str = "For receipts that did not fit: read the matching record's recovery_selector with its artifact_id, or this artifact if null.";

pub(crate) async fn retained_plan_context(sess: &Session) -> CodexResult<Option<ResponseItem>> {
    use crate::context::ContextualUserFragment;
    use crate::context::InternalContextSource;
    use crate::context::InternalModelContextFragment;

    let Some((plan, lineage)) = sess.services.plan_store.snapshot_with_lineage().await else {
        return Ok(None);
    };
    let remaining = lineage.remaining_requirement_view(&plan);
    let mut retained = serde_json::json!({
        "revision": crate::plan_store::plan_revision_with_lineage(Some(&plan), &lineage),
        "current_plan": plan,
        "step_ids": plan.plan.iter().map(|step| lineage.step_id(&step.step)).collect::<Vec<_>>(),
        "lineage": lineage.checklist_metadata(),
        "remaining_requirements": remaining.text,
        "pinned_requirements": lineage.pinned_requirements(&plan),
        "obligations": lineage.obligation_summary(&plan),
    });
    if !remaining.operations.is_empty() {
        retained["obligations"]["remaining_operations"] = serde_json::json!(remaining.operations);
    }
    if let Some(states) = lineage.step_states(&plan) {
        retained["step_states"] = serde_json::json!(states);
    }
    let inventory = lineage.inventory();
    if !inventory.is_empty() {
        retained["inventory"] = serde_json::json!(inventory);
    }
    let serialized = serde_json::to_string(&retained)
        .map_err(|error| CodexErr::Fatal(format!("could not preserve compaction plan: {error}")))?;
    let mut body = String::from(STORED_CHECKLIST);
    if approx_token_count(&serialized) <= COMPACT_TASK_STATE_MAX_TOKENS {
        body.push_str(&serialized);
    } else {
        let counts = lineage.obligation_summary(&plan);
        let mut shown = serde_json::json!({
            "revision": retained["revision"],
            "current_plan": retained["current_plan"],
            "step_ids": retained["step_ids"],
            "unresolved_count": counts.unresolved.len(),
            "completed_count": counts.completed,
            "withdrawn_count": counts.withdrawn,
        });
        if let Some(states) = retained.get("step_states") {
            shown["step_states"] = states.clone();
        }
        // Inputs and inventory grow with the task; the steps rarely do. Withhold
        // the steps only when they are too long themselves.
        let elsewhere = if approx_token_count(&shown.to_string()) <= COMPACT_TASK_STATE_MAX_TOKENS {
            OBLIGATIONS_ELSEWHERE
        } else {
            if let Some(fields) = shown.as_object_mut() {
                fields.remove("current_plan");
                fields.remove("step_ids");
                fields.remove("step_states");
            }
            CHECKLIST_ELSEWHERE
        };
        body.push_str(&shown.to_string());
        let recovery = persist_compaction_recovery(
            sess,
            CanonicalToolResult::json(serde_json::json!({"items": [retained]})),
        )
        .await?;
        body.push_str(elsewhere);
        body.push_str(&recovery.text);
    }
    Ok(Some(compaction_context_message(
        InternalModelContextFragment::new(
            InternalContextSource::from_static("compaction_plan"),
            body,
        )
        .render(),
    )))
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
        let mut archive = serde_json::json!({"items": [&items[index]]});
        index_archive(&mut archive, std::slice::from_ref(&items[index]), &[], &Default::default());
        let recovery = persist_compaction_recovery(sess, CanonicalToolResult::json(archive)).await?;
        let pin = serde_json::json!({
            "kind": UNREAD_TOOL_OUTPUT_KIND,
            "unresolved": true,
            "effects_state": "unknown",
            "outcome_unknown": true,
            "retry_safe": false,
            "instruction": UNREAD_RESULT,
            "recovery": serde_json::from_str::<serde_json::Value>(&recovery.text)
                .map_err(|error| CodexErr::Fatal(format!("invalid compaction recovery reference: {error}")))?,
        }).to_string();
        pinned += 1;
        total = total.saturating_sub(tokens).saturating_add(approx_token_count(&pin));
        match &mut items[index] {
            ResponseItem::FunctionCallOutput { output, .. }
            | ResponseItem::CustomToolCallOutput { output, .. } => {
                crate::tool_history::replace_model_visible_output_text(&mut output.body, pin);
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

struct CompactionRecoverySidecar {
    artifact_id: String,
    text: String,
}

async fn persist_compaction_recovery(
    sess: &Session,
    canonical: CanonicalToolResult,
) -> CodexResult<CompactionRecoverySidecar> {
    // Content-specific origins avoid both duplicate retry archives and keeping
    // unrelated archives alive through a shared synthetic call identity.
    let origin = format!("compaction-recovery:{}", canonical.sha256);
    let artifact_id = sess
        .retain_exact_source(&origin, &canonical)
        .await
        .map_err(|error| match error {
            ExactSourceError::Incomplete(_) => CodexErr::Fatal(
                "Compaction could not preserve exact unresolved text; original history was retained."
                    .to_string(),
            ),
            ExactSourceError::Registration(error) => error,
        })?;
    // The sidecar may become the only surviving reference. Persist its owner
    // before replacement history can retire the exact source text.
    sess.flush_tool_history_persistence().await?;
    let text = compaction_text_recovery_sidecar(&canonical, &artifact_id);
    Ok(CompactionRecoverySidecar { artifact_id, text })
}

fn compaction_text_recovery_with_source(
    items: Vec<ResponseItem>,
    summarized_items: &[(usize, ObservationKind, ResponseItem)],
    omitted_images: &std::collections::BTreeSet<(usize, usize)>,
    overflow_omissions: Vec<serde_json::Value>,
    unsettled_tools: Option<serde_json::Value>,
) -> CanonicalToolResult {
    let exact_items = items
        .into_iter()
        .filter(is_recovery_message)
        .collect::<Vec<_>>();
    let mut value = serde_json::json!({
        "version": 1,
        "kind": "local_compaction_text_recovery",
        "instruction": ARCHIVED_INPUT,
        "items": exact_items,
    });
    let mut archive = Vec::with_capacity(summarized_items.len());
    if !summarized_items.is_empty() {
        // Exclude private reasoning. Public assistant conclusions and tool
        // observations remain exact, including qualifications omitted by the
        // generated handoff.
        let mut index = serde_json::Map::new();
        let mut by_turn = std::collections::BTreeMap::<
            &str, std::collections::BTreeMap<ObservationKind, Vec<usize>>,
        >::new();
        for (position, kind, item) in summarized_items {
            if !matches!(item, ResponseItem::Reasoning { .. }) {
                index.insert(position.to_string(), archive.len().into());
                by_turn.entry(item.turn_id().unwrap_or_default())
                    .or_default().entry(*kind).or_default().push(archive.len());
                archive.push(item);
            }
        }
        // One scalar per public item, no payload previews or growing inline
        // directory. The latest answer is directly addressable at occurrence 0.
        for kinds in by_turn.values_mut() {
            for positions in kinds.values_mut() {
                positions.reverse();
            }
        }
        value["summarized_items"] = serde_json::json!(archive);
        value["summary_index"] = index.into();
        value["summary_by_turn"] = serde_json::json!(by_turn);
        value["summary_is_lossless"] = false.into();
        value["instruction"] = format!("{ARCHIVE_SCOPE} {ARCHIVED_SOURCE}").into();
    }
    index_archive(&mut value, &exact_items, &archive, omitted_images);
    if !overflow_omissions.is_empty() {
        value["omissions"] = overflow_omissions.into();
    }
    if let Some(unsettled_tools) = unsettled_tools {
        value[UNSETTLED_TOOLS_ARCHIVE_FIELD] = unsettled_tools;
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
                    true, true,
                ))
            })
            .max()
            .unwrap_or_else(|| unreachable!("compaction recovery always has a sidecar shape"))
    })
}

fn compaction_text_recovery_sidecar(
    canonical: &CanonicalToolResult,
    artifact_id: &str,
) -> String {
    let has_field = |name: &str| {
        canonical
            .value
            .as_ref()
            .is_some_and(|value| value.get(name).is_some())
    };
    compaction_text_recovery_sidecar_text(
        artifact_id,
        &canonical.sha256,
        canonical.exact_bytes,
        has_field("summarized_items"),
        has_field("omissions"),
        has_field("by_turn"), has_field("omitted_images"),
    )
}

const ARCHIVE_INDEX: &str = concat!(
    "Use json_pointer /by_turn/<turn_id>/<items|summarized_items|calls>/<item_id or call_id>/<occurrence> ",
    "(0 newest per collection, empty ID if unknown; escape ~ as ~0 and / as ~1). ",
    "Use the returned selector or images/<ordinal> (0 first) with this artifact_id, not a current disk path."
);
fn compaction_text_recovery_sidecar_text(
    artifact_id: &str,
    canonical_sha256: &str,
    canonical_bytes: u64,
    has_summarized_items: bool,
    has_omissions: bool,
    indexed: bool,
    omitted_images: bool,
) -> String {
    let mut value = serde_json::json!({
        "version": 1,
        "kind": "local_compaction_text_recovery",
        "artifact_id": artifact_id,
        "canonical_sha256": canonical_sha256,
        "canonical_bytes": canonical_bytes,
        "complete": true,
        "unavailable_ranges": [],
        "instruction": OMITTED_MATERIAL
    });
    if has_summarized_items {
        value["summary_is_lossless"] = false.into();
        value["source_selector"] =
            serde_json::json!({"kind":"json_pointer", "pointer":"/summarized_items"});
        value["instruction"] =
            format!("{ARCHIVE_SCOPE} {SUMMARIZED_ORIGINALS} {ARCHIVED_SOURCE}").into();
    }
    if indexed {
        value["index_instruction"] = ARCHIVE_INDEX.into();
    }
    if omitted_images {
        value["omitted_image_selector"] = serde_json::json!({"kind":"json_pointer", "pointer":"/omitted_images"});
    }
    if has_omissions {
        value["omission_selector"] =
            serde_json::json!({"kind":"json_pointer", "pointer":"/omissions"});
        value["omission_instruction"] = OMISSION_RECORDS.into();
    }
    value.to_string()
}
