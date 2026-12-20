//! Model-visible output selection, authenticated recovery and bounded delivery.

mod response;

use rendering::BoundedModelProjection;
pub(super) use response::consolidated_history_output_text;
pub(super) use response::history_output_text;
pub(crate) use response::ModelToolProjection;
pub(super) use response::valid_owner_drained_receipt;

mod admission;
mod fragments;
mod recovery;
mod rendering;

use std::sync::Arc;
use codex_protocol::models::ResponseInputItem;
use codex_tools::CanonicalToolResult;
use codex_tools::ToolName;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputProjectionFragment;
use codex_tools::ToolOutputProjectionJsonPointer;
use codex_tools::ToolOutputProjectionRange;
use codex_tools::ToolProjectionInclusion;
use codex_tools::ToolProjectionV1;
use codex_utils_output_truncation::approx_token_count;
use serde_json::Value;
use crate::tools::command_output_artifact::attach_canonical_output_artifact;

use admission::admission_only_artifact_is_profitable;
pub(super) use admission::admission_tracking_enabled;
pub(crate) use admission::precomputed_projection_source_dependencies;
pub(super) use admission::projection_admission_required;
pub(super) use admission::projection_is_provider_visible;
pub(crate) use admission::with_precomputed_projection_source_dependencies;
pub(super) use admission::prepare_model_projection;
use fragments::bounded_fragment_text;
use recovery::append_projection_recovery;
use recovery::cell_recovery_note;
use recovery::cell_recovery_pages;
use recovery::cell_recovery_section_selector;
use recovery::CELL_RECOVERY_START;
use recovery::drain_predetermined_artifact_selectors;
use recovery::drained_content_survived;
use recovery::mark_delivered_recovery_sections;
use recovery::validated_omitted_predetermined_selectors;
pub(super) use rendering::preserved_non_text_content;
use rendering::projected_response_item;
use rendering::render_projection_with_exact_metrics;
use rendering::serialize_projection_fragments;

const MIN_PROJECTION_ENVELOPE_TOKENS: usize = 64;

pub(super) struct ModelProjectionInput {
    fragments: Vec<ToolOutputProjectionFragment>,
    outcome: ToolOutputOutcome,
    essential_inline: Value,
    origin_call_id: String,
    selection_facts: ProjectionSelectionFacts,
    applied_token_limit: usize,
    cell_token_limit: Option<usize>,
    direct_history_bytes: usize,
    projected_text: String,
    preserved_content: Vec<Value>,
    non_text_tokens: usize,
    non_text_bytes: usize,
    codex_home: std::path::PathBuf,
    thread_id: String,
    tool_name: String,
    canonical: CanonicalToolResult,
    original_output_sha256: String,
    original_output_tokens: u64,
    original_output_text: String,
    invocation_sha256: Option<String>,
    semantic_class: String,
    source_dependencies: std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>,
    projection_truncated: bool,
    /// The producer or truncation needs a durable canonical artifact.
    canonical_artifact_required: bool,
    /// These packets can have recovery, but are ineligible for retirement.
    live_code_mode_output: bool,
    /// Recovery-only projections have no retirement candidate to register.
    recovery_owner: Option<Arc<crate::session::Session>>,
    predetermined_ranges: Vec<ToolOutputProjectionRange>,
    predetermined_json_pointers: Vec<ToolOutputProjectionJsonPointer>,
    original_response: ResponseInputItem,
    materialization: ProjectionMaterialization,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProjectionMaterialization {
    AdmissionOnly,
    CanonicalArtifact,
    InlineCarrier,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ProjectionSelectionFacts {
    mode: &'static str,
    available_fragments: usize,
    selected_fragments: usize,
    exact_duplicates_removed: usize,
    selected_ids: Vec<String>,
    omitted_inline_ids: Vec<String>,
    partial_ids: Vec<String>,
}

pub(super) fn generic_projection_is_exempt(tool_name: &ToolName, force_inline_carrier: bool) -> bool {
    (tool_name.namespace.is_none() && tool_name.name == "read_tool_output")
        // MCP handlers already own provider-safe truncation and typed content
        // shaping. Re-projecting their results can replace image content with
        // a text artifact and can supersede distinct parallel call/output
        // pairs when their arguments and results happen to be identical.
        || tool_name
            .namespace
            .as_deref()
            .is_some_and(|namespace| namespace.starts_with("mcp__"))
        || (crate::tools::code_mode::is_orchestration_tool_name(tool_name) && !force_inline_carrier)
}

fn projection_packet_token_limit(
    has_owner_drained_continuations: bool,
    ordinary_limit: usize,
    hard_limit: usize,
) -> usize {
    if has_owner_drained_continuations {
        hard_limit
    } else {
        ordinary_limit
    }
}

pub(super) async fn project_model_output(input: ModelProjectionInput) -> Option<ModelToolProjection> {
    let ModelProjectionInput {
        fragments,
        outcome,
        essential_inline,
        origin_call_id,
        selection_facts,
        mut applied_token_limit,
        cell_token_limit,
        direct_history_bytes,
        projected_text,
        mut preserved_content,
        non_text_tokens,
        non_text_bytes,
        codex_home,
        thread_id,
        tool_name,
        mut canonical,
        original_output_sha256,
        original_output_tokens,
        original_output_text,
        invocation_sha256,
        semantic_class,
        source_dependencies,
        projection_truncated,
        canonical_artifact_required,
        live_code_mode_output,
        recovery_owner,
        predetermined_ranges,
        predetermined_json_pointers,
        original_response,
        materialization,
    } = input;
    let canonical_sha256 = canonical.sha256.clone();
    let successful = matches!(&outcome, ToolOutputOutcome::Success);
    let total_applied_token_limit = applied_token_limit;
    let visible_output_truncated = essential_inline
        .get(crate::tools::code_mode::VISIBLE_OUTPUT_TRUNCATED_KEY)
        == Some(&Value::Bool(true));
    let missing_selector = essential_inline.get("cell_output_recovery_selector");
    let cell_pages = (materialization != ProjectionMaterialization::CanonicalArtifact
        && visible_output_truncated)
        .then(|| missing_selector.and_then(|selector| cell_recovery_pages(&canonical, selector)))
        .flatten();
    if let Some(pages) = &cell_pages {
        pages.add_recovery_directory(&mut canonical);
    }
    // Make the canonical artifact durable before spending time on the inline
    // projection. If projection later fails or is cancelled, recovery still
    // has the complete canonical output to work from.
    // Small, complete admission-only outputs stay inline: nothing needs to
    // recover them and a receipt would not be smaller than the output.
    let lazy_inline_admission = materialization == ProjectionMaterialization::AdmissionOnly
        && !canonical_artifact_required
        && !admission_only_artifact_is_profitable(&canonical);
    let persisted_artifact =
        if (materialization == ProjectionMaterialization::InlineCarrier && recovery_owner.is_none())
            || lazy_inline_admission {
            None
        } else {
            let existing_artifact_id = essential_inline
                .get("raw_output_artifact_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let mut artifact_created = recovery_owner.is_some() || existing_artifact_id.is_none();
            let artifact = if let Some(owner) = recovery_owner {
                owner.create_source_snapshot_artifact(origin_call_id.clone(), Arc::new(canonical.clone()), None).await
            } else if let Some(artifact_id) = existing_artifact_id {
                let attached = attach_canonical_output_artifact(&codex_home, &thread_id, &artifact_id, &canonical)
                    .await;
            if attached.complete && attached.retained_bytes == canonical.exact_bytes {
                attached
            } else {
                // A cumulative stream and this poll's packet are different
                // coordinate spaces. Never weaken exact-byte attachment.
                artifact_created = true;
                crate::tools::command_output_artifact::create_tool_history_output_artifact(
                    &codex_home,
                    &thread_id,
                    &canonical,
                )
                .await
            }
        } else {
            crate::tools::command_output_artifact::create_tool_history_output_artifact(
                &codex_home,
                &thread_id,
                &canonical,
            )
            .await
        };
        let artifact_id = artifact.artifact_id();
        if let Some(artifact_id) = artifact_id
            && artifact.complete
            && artifact.retained_bytes == canonical.exact_bytes
            && artifact.unavailable_ranges.is_empty()
            && (artifact_created
                || crate::tools::command_output_artifact::protect_active_tool_history_artifact(
                    &codex_home,
                    &thread_id,
                    &artifact_id,
                    canonical.exact_bytes,
                    &canonical.sha256,
                )
                .await
                .is_ok())
        {
            Some((artifact, artifact_id, artifact_created))
        } else {
            None
        }
    };
    let preserve_non_text_content = !preserved_content.is_empty()
        && non_text_tokens <= applied_token_limit.saturating_sub(MIN_PROJECTION_ENVELOPE_TOKENS);
    let retained_non_text_tokens = if preserve_non_text_content {
        non_text_tokens
    } else {
        0
    };
    let retained_non_text_bytes = if preserve_non_text_content {
        non_text_bytes
    } else {
        0
    };
    if preserve_non_text_content {
        preserved_content.clear();
        applied_token_limit = applied_token_limit.saturating_sub(non_text_tokens).max(1);
    }
    let outcome = match outcome {
        ToolOutputOutcome::Success => "success",
        ToolOutputOutcome::Failure => "failure",
        ToolOutputOutcome::TimedOut => "timeout",
        ToolOutputOutcome::Yielded => "yielded",
        ToolOutputOutcome::Skipped => "skipped",
    };
    let inline_carrier = materialization == ProjectionMaterialization::InlineCarrier;
    if inline_carrier {
        let mut essential_inline = essential_inline.clone();
        // The canonical body includes archival-only nested diagnostics.
        // Use the cell's fitted display, including its live command controls.
        let projected_text = &original_output_text;
        let artifact_id = persisted_artifact.as_ref().map(|(_, id, _)| id.clone());
        // Recovery belongs to the envelope, never to a substring of tool output.
        if let Some(id) = artifact_id.as_deref() {
            let selector = if cell_pages.is_some() {
                cell_recovery_section_selector(CELL_RECOVERY_START)
            } else {
                let mut selector = missing_selector.cloned().unwrap_or_else(|| {
                    serde_json::json!({"kind":"bytes","start":0,"end":canonical.exact_bytes.min(4096)})
                });
                if let Some(selector) = selector.as_object_mut() {
                    selector.remove("ranges");
                }
                selector
            };
            essential_inline["cell_output_recovery"] = serde_json::json!({
                "tool": "read_tool_output",
                "arguments": {"artifact_id": id, "selectors": [selector]},
            });
        } else if visible_output_truncated {
            essential_inline["cell_output_recovery"] = serde_json::json!({"status":"saved_output_unavailable"});
        }
        let result_value = serde_json::json!({
            "essential": essential_inline,
            "selection": {
                "mode": selection_facts.mode,
                "origin_call_id": origin_call_id,
                "available_fragments": selection_facts.available_fragments,
                "selected_fragments": selection_facts.selected_fragments,
                "exact_duplicates_removed": selection_facts.exact_duplicates_removed,
                "selected_ids": selection_facts.selected_ids,
                "omitted_inline_ids": selection_facts.omitted_inline_ids,
                "partial_ids": selection_facts.partial_ids,
            },
            "selected_text": projected_text,
            "preserved_content": preserved_content,
            "artifact": null,
        });
        let mut envelope = ToolProjectionV1 {
            version: 1,
            tool: tool_name.clone(),
            outcome: outcome.to_string(),
            canonical_sha256: canonical.sha256.clone(),
            canonical_bytes: canonical.exact_bytes,
            canonical_approximate_tokens: canonical.approximate_tokens,
            canonical_complete: canonical.complete,
            model_bytes: 0,
            model_approximate_tokens: 0,
            artifact_id,
            sections: Vec::new(),
            omitted_sections: Vec::new(),
            result: result_value,
        };
        let rendered = render_projection_with_exact_metrics(&mut envelope)?;
        // If the header alone displaces producer output, use ordinary
        // admission below, including its compact recovery notice. Recutting
        // this packet would invalidate the producer's exact gap selectors.
        if envelope.model_approximate_tokens <= applied_token_limit as u64
            && cell_token_limit.is_none_or(|cap|
                codex_utils_output_truncation::model_token_count_capped(&rendered, cap) <= cap)
        {
            let bounded = BoundedModelProjection::Envelope {
                envelope: Box::new(envelope),
                rendered,
            };
            let rendered = bounded.rendered();
            let projected_tokens = approx_token_count(rendered)
                .saturating_add(retained_non_text_tokens) as u64;
            let model_bytes = rendered.len().saturating_add(retained_non_text_bytes) as u64;
            return Some(ModelToolProjection {
                deferred_cell_recovery: None,
                original_response,
                bounded,
                passthrough_response: false,
                preserve_non_text_content,
                candidate: None,
                projected_tokens,
                canonical_bytes: canonical.exact_bytes,
                canonical_tokens: canonical.approximate_tokens,
                canonical_sha256,
                model_bytes,
                artifact_created: persisted_artifact.as_ref().is_some_and(|(_, _, created)| *created),
                artifact_reused: persisted_artifact.as_ref().is_some_and(|(_, _, created)| !*created),
                projection_truncated: visible_output_truncated,
                omitted_sections: 0,
                deterministic_continuation_receipt: None,
                deterministic_continuation_content: Vec::new(),
                source_dependencies,
                applied_token_limit: total_applied_token_limit,
                cell_token_limit,
                response_non_text_tokens: retained_non_text_tokens,
                response_non_text_bytes: retained_non_text_bytes,
            });
        }
    }
    // Admission preserves the producer's packet rather than applying the
    // hypothetical generic projection. Count its actual truncation, including
    // when artifact storage fails, without projecting nested results twice.
    let producer_limit = essential_inline
        .get("cell_output_packet_token_limit")
        .and_then(Value::as_u64)
        .and_then(|limit| usize::try_from(limit).ok());
    let fit_limit = producer_limit.into_iter().chain(cell_token_limit).min();
    let fits_cell_packet = |text: &str| fit_limit.is_none_or(|limit| {
        codex_utils_output_truncation::model_token_count(text) <= limit
    });
    // A tiny soft request can leave only mandatory controls. Never recut
    // those or widen the discretionary text budget to deliver the recovery
    // ID. Check the entire joined control against the actual cell ceiling.
    let append_control = |notice: &str| {
        let text = if original_output_text.is_empty() {
            notice.to_owned()
        } else {
            format!("{original_output_text}\n{notice}")
        };
        cell_token_limit.or(fit_limit).is_none_or(|limit| {
            codex_utils_output_truncation::model_token_count_capped(&text, limit) <= limit
        }).then_some(text)
    };
    let admission_only_fallback = || {
        let text = if visible_output_truncated {
            append_control("[output truncated; saved output unavailable]")
                .or_else(|| append_control("[output truncated]"))
                .unwrap_or_else(|| original_output_text.clone())
        } else {
            original_output_text.clone()
        };
        let response = if text != original_output_text {
            projected_response_item(original_response.clone(), text.clone(), true)
        } else {
            original_response.clone()
        };
        let bounded = BoundedModelProjection::Fallback {
            rendered: text.clone(),
        };
        ModelToolProjection {
            deferred_cell_recovery: (visible_output_truncated && text == original_output_text)
                .then(|| super::feedback::model_delivery_unavailable_receipt(&origin_call_id)),
            original_response: response,
            bounded,
            passthrough_response: true,
            preserve_non_text_content: true,
            candidate: None,
            projected_tokens: approx_token_count(&text).saturating_add(non_text_tokens) as u64,
            canonical_bytes: canonical.exact_bytes,
            canonical_tokens: canonical.approximate_tokens,
            canonical_sha256: canonical_sha256.clone(),
            model_bytes: text.len().saturating_add(non_text_bytes) as u64,
            artifact_created: false,
            artifact_reused: false,
            projection_truncated: visible_output_truncated,
            omitted_sections: 0,
            deterministic_continuation_receipt: None,
            deterministic_continuation_content: Vec::new(),
            source_dependencies: source_dependencies.clone(),
            applied_token_limit: total_applied_token_limit,
            cell_token_limit,
            response_non_text_tokens: retained_non_text_tokens,
            response_non_text_bytes: retained_non_text_bytes,
        }
    };
    let Some((artifact, artifact_id, artifact_created)) = persisted_artifact else {
        return (materialization != ProjectionMaterialization::CanonicalArtifact
            || (essential_inline.get("raw_output_artifact_id").and_then(Value::as_str).is_some()
                && approx_token_count(&original_output_text).saturating_add(non_text_tokens)
                    <= total_applied_token_limit))
            .then(admission_only_fallback);
    };
    let supersession_identity = invocation_sha256.map(|invocation_sha256| {
        format!(
            "authorized-v1:{tool_name}:{invocation_sha256}:{}",
            canonical.sha256
        )
    });
    if materialization != ProjectionMaterialization::CanonicalArtifact {
        // An unmerged carrier still has pending custody. Preserve controls
        // and never retire it as ordinary terminal history.
        let live_code_mode_output = live_code_mode_output || inline_carrier;
        // Code mode bounds its own packet before admission. When that packet
        // dropped output, name the durable canonical artifact so the omitted
        // range is recoverable without rerunning the producer.
        let mut deferred_cell_recovery = None;
        let (original_response, original_output_text) = if visible_output_truncated {
            let qualified = &original_output_text;
            let selector = missing_selector.cloned().map(|mut selector| {
                // `ranges` is internal paging input, not a read_tool_output field.
                if let Some(selector) = selector.as_object_mut() {
                    selector.remove("ranges");
                }
                selector
            }).unwrap_or_else(|| {
                serde_json::json!({"kind":"bytes", "start":0, "end":canonical.exact_bytes.min(4096)})
            });
            let compact_selector = if cell_pages.is_some() {
                cell_recovery_section_selector(CELL_RECOVERY_START)
            } else {
                selector
            };
            let scope = if missing_selector.is_some() { "omitted_output" } else { "prefix_discovery" };
            let compact = serde_json::json!({
                "output_truncated": true,
                "artifact_id": artifact_id,
                "recovery_tool": "read_tool_output",
                "recovery_scope": scope,
                "recovery": {"tool":"read_tool_output", "arguments": {
                    "artifact_id":artifact_id, "selectors":[compact_selector]
                }}
            });
            let fits = fits_cell_packet;
            let mut compact_text = || {
                let full = format!("{qualified}\n{compact}");
                if fits(&full) {
                    return full;
                }
                let minimal = serde_json::json!({"output_truncated": true, "artifact_id": artifact_id}).to_string();
                let Some(joined) = append_control(&minimal) else {
                    let id = serde_json::json!({"artifact_id":artifact_id}).to_string();
                    if let Some(text) = append_control(&id)
                        .or_else(|| append_control(&format!("artifact_id:{artifact_id}")))
                    {
                        return text;
                    }
                    // The existing ordered delivery receipt travels separately
                    // from the bounded text. Never widen the packet or suggest
                    // replaying a cell whose effects may already be committed.
                    deferred_cell_recovery = Some(super::feedback::cell_recovery_receipt(
                        &origin_call_id, &artifact_id,
                    ));
                    return append_control("[output truncated]").unwrap_or_else(|| qualified.clone());
                };
                if live_code_mode_output || !fits(&joined) {
                    return joined;
                }
                // A second cut can remove lines outside the producer's gaps.
                // In that case offer the entire canonical output, not a stale
                // omission directory. A tiny budget may fit only the ID.
                let mut recovery = compact.clone();
                recovery["recovery_scope"] = "full_output".into();
                recovery["recovery"]["arguments"]["selectors"] = serde_json::json!([
                    {"kind":"bytes", "start":0, "end":canonical.exact_bytes}
                ]);
                let tail = recovery.to_string();
                if !fits(&tail) {
                    return joined;
                }
                let mut budget = fit_limit.unwrap_or(usize::MAX).saturating_sub(
                    codex_utils_output_truncation::model_token_count(&tail),
                );
                while budget > 0 {
                    let preview = bounded_fragment_text(qualified, budget);
                    let joined = format!("{preview}\n{tail}");
                    if fits(&joined) {
                        return joined;
                    }
                    budget /= 2;
                }
                tail
            };
            let text = if let Some(pages) = &cell_pages {
                let continuation = pages.continuation();
                let mut notice = compact.clone();
                notice["recovery"]["arguments"]["selectors"] = serde_json::json!(pages.selectors);
                notice["recovery"]["arguments"]["max_bytes"] = pages.max_bytes.into();
                notice["recovery"]["arguments"]["cell_recovery"] = true.into();
                if pages.selectors.len() > 1 || continuation.is_some() {
                    notice["note"] =
                        cell_recovery_note(pages.selectors.len(), continuation.is_some()).into();
                }
                if let Some(continuation) = continuation {
                    notice["continuation"] = continuation;
                }
                let text = format!("{qualified}\n{notice}");
                if fits(&text) {
                    text
                } else {
                    // First preserve the original executable recovery arguments
                    // without prose, then fall back to their durable directory.
                    notice.as_object_mut()?.remove("note");
                    let text = format!("{qualified}\n{notice}");
                    if fits(&text) { text } else { compact_text() }
                }
            } else {
                compact_text()
            };
            (
                projected_response_item(original_response, text.clone(), true),
                text,
            )
        } else {
            (original_response, original_output_text)
        };
        let bounded = BoundedModelProjection::Fallback {
            rendered: original_output_text.clone(),
        };
        return Some(ModelToolProjection {
            deferred_cell_recovery,
            original_response,
            bounded,
            passthrough_response: true,
            preserve_non_text_content: true,
            candidate: (!live_code_mode_output).then(|| crate::tool_history::ToolHistoryCandidate {
                call_id: origin_call_id,
                tool_identity: tool_name,
                semantic_class,
                successful,
                source_dependencies: source_dependencies.clone(),
                source_dependencies_current: true,
                artifact_id,
                artifact_bytes: canonical.exact_bytes,
                artifact_sha256: canonical.sha256,
                original_output_sha256,
                original_tokens: original_output_tokens,
                preserved_non_text_tokens: Some(non_text_tokens as u64),
                bounded_model_output: Arc::new(original_output_text.clone()),
                complete: canonical.complete,
                projection_eligible: true,
                proof_identity: None,
                supersession_identity,
                consumed_by_generation: None,
                derived: Default::default(),
            }),
            projected_tokens: approx_token_count(&original_output_text)
                .saturating_add(non_text_tokens) as u64,
            canonical_bytes: canonical.exact_bytes,
            canonical_tokens: canonical.approximate_tokens,
            canonical_sha256: canonical_sha256.clone(),
            model_bytes: original_output_text.len().saturating_add(non_text_bytes) as u64,
            artifact_created,
            artifact_reused: !artifact_created,
            projection_truncated: visible_output_truncated,
            omitted_sections: 0,
            deterministic_continuation_receipt: None,
            deterministic_continuation_content: Vec::new(),
            source_dependencies,
            applied_token_limit: total_applied_token_limit,
            cell_token_limit,
            response_non_text_tokens: retained_non_text_tokens,
            response_non_text_bytes: retained_non_text_bytes,
        });
    }
    let preserved_content_start = preserved_content.len();
    let result_value = serde_json::json!({
        "essential": essential_inline,
        "selection": {
            "mode": selection_facts.mode,
            "origin_call_id": origin_call_id.clone(),
            "available_fragments": selection_facts.available_fragments,
            "selected_fragments": selection_facts.selected_fragments,
            "exact_duplicates_removed": selection_facts.exact_duplicates_removed,
            "selected_ids": selection_facts.selected_ids,
            "omitted_inline_ids": selection_facts.omitted_inline_ids,
            "partial_ids": selection_facts.partial_ids,
        },
        "selected_text": "",
        "preserved_content": preserved_content,
        "artifact": {
            "retained_bytes": artifact.retained_bytes,
            "complete": artifact.complete,
            "unavailable_ranges": artifact.unavailable_ranges,
            "error": artifact.error,
        }
    });
    let omitted_sections = canonical
        .sections
        .iter()
        .filter(|section| section.inclusion == ToolProjectionInclusion::Omitted)
        .map(|section| section.id.clone())
        .collect::<Vec<_>>();
    let envelope = ToolProjectionV1 {
        version: 1,
        tool: tool_name.clone(),
        outcome: outcome.to_string(),
        canonical_sha256: canonical.sha256.clone(),
        canonical_bytes: canonical.exact_bytes,
        canonical_approximate_tokens: canonical.approximate_tokens,
        canonical_complete: canonical.complete,
        model_bytes: 0,
        model_approximate_tokens: 0,
        artifact_id: Some(artifact_id.clone()),
        sections: canonical.sections.clone(),
        omitted_sections,
        result: result_value,
    };
    let (bounded, drained_content, deterministic_continuation_receipt) = {
        let may_drain = !predetermined_ranges.is_empty() || !predetermined_json_pointers.is_empty();
        let original_envelope = may_drain.then(|| envelope.clone());
        let fitted =
            serialize_projection_fragments(envelope, &projected_text, &fragments, applied_token_limit, &[])?;
        let mut merged = None;
        if let Some(mut original_envelope) = original_envelope {
            let base = fitted.envelope()?;
            let (ranges, pointers) = validated_omitted_predetermined_selectors(
                &predetermined_ranges,
                &predetermined_json_pointers,
                &base.sections,
                &canonical.json_pointers,
            );
            if !ranges.is_empty() || !pointers.is_empty() {
                let mut carrier = original_envelope.clone();
                carrier.result["selected_text"] = Value::String(String::new());
                for section in &mut carrier.sections {
                    section.inclusion = ToolProjectionInclusion::Omitted;
                }
                carrier.omitted_sections = carrier.sections.iter().map(|section| section.id.clone()).collect();
                let carrier_tokens =
                    approx_token_count(&render_projection_with_exact_metrics(&mut carrier)?);
                let recovery_budget = applied_token_limit
                    .saturating_sub(carrier_tokens.min(base.model_approximate_tokens as usize));
                let (content, receipt) = drain_predetermined_artifact_selectors(
                    &codex_home,
                    &thread_id,
                    &artifact_id,
                    &canonical.sha256,
                    &ranges,
                    &pointers,
                    &base.sections,
                    &canonical.json_pointers,
                    recovery_budget,
                    Some(&canonical),
                )
                .await;
                if let Some(receipt) = receipt {
                    let mut with_content = base.clone();
                    append_projection_recovery(&mut with_content, &content);
                    mark_delivered_recovery_sections(&mut with_content, &content);
                    let rendered = render_projection_with_exact_metrics(&mut with_content)?;
                    let recovered = if with_content.model_approximate_tokens
                        <= applied_token_limit as u64
                    {
                        Some(BoundedModelProjection::Envelope {
                            envelope: Box::new(with_content),
                            rendered,
                        })
                    } else {
                        append_projection_recovery(&mut original_envelope, &content);
                        serialize_projection_fragments(
                            original_envelope,
                            &projected_text,
                            &fragments,
                            applied_token_limit,
                            &content,
                        )
                    };
                    if let Some(recovered) = recovered
                        && recovered.envelope().is_some_and(|envelope| {
                            drained_content_survived(envelope, preserved_content_start, &content)
                        })
                    {
                        merged = Some((recovered, content, Some(receipt)));
                    }
                }
            }
        }
        // This fit is already final if no authenticated content was added.
        merged.unwrap_or((fitted, Vec::new(), None))
    };
    // Mandatory controls can exceed a soft request. A hard history cut
    // would corrupt their JSON and could falsely acknowledge a merged read.
    // Keep only a complete recovery identity when the carrier cannot fit.
    let history_overflow = bounded.rendered().len() > direct_history_bytes;
    let projection_truncated = projection_truncated || history_overflow;
    let (bounded, drained_content, deterministic_continuation_receipt) =
        if history_overflow {
            let mut compact = bounded.envelope()?.clone();
            compact.result = serde_json::json!({"selected_text":""});
            compact.omitted_sections = compact.sections.iter().map(|section| section.id.clone()).collect();
            let notice = serde_json::json!({"complete":false,"output_truncated":true,
                "artifact_id":artifact_id,"recovery_tool":"read_tool_output"});
            let rendered = [
                notice.to_string(),
                serde_json::json!({"artifact_id":artifact_id,"complete":false}).to_string(),
                serde_json::json!({"artifact_id":artifact_id}).to_string(),
                r#"{"complete":false}"#.to_owned(), "{}".to_owned(),
            ].into_iter().find(|s| s.len() <= direct_history_bytes).unwrap_or_default();
            compact.model_bytes = rendered.len() as u64;
            compact.model_approximate_tokens = approx_token_count(&rendered) as u64;
            (BoundedModelProjection::Envelope { envelope: Box::new(compact), rendered }, Vec::new(), None)
        } else {
            (bounded, drained_content, deterministic_continuation_receipt)
        };
    let final_envelope = bounded.envelope()?;
    let omitted_section_count = final_envelope.omitted_sections.len() as u64;
    let projection_truncated = projection_truncated
        || final_envelope.result["selected_text"].as_str() != Some(projected_text.as_str());
    let rendered = bounded.rendered().to_string();
    let projected_tokens =
        approx_token_count(&rendered).saturating_add(retained_non_text_tokens) as u64;
    let model_bytes = rendered.len().saturating_add(retained_non_text_bytes) as u64;
    let deterministic_continuation_content = if deterministic_continuation_receipt.is_some() {
        drained_content
    } else {
        Vec::new()
    };
    Some(ModelToolProjection {
        deferred_cell_recovery: None,
        original_response,
        bounded,
        passthrough_response: false,
        preserve_non_text_content,
        candidate: Some(crate::tool_history::ToolHistoryCandidate {
            call_id: origin_call_id,
            tool_identity: tool_name,
            semantic_class,
            successful,
            source_dependencies: source_dependencies.clone(),
            source_dependencies_current: true,
            artifact_id,
            artifact_bytes: canonical.exact_bytes,
            artifact_sha256: canonical.sha256,
            original_output_sha256,
            original_tokens: original_output_tokens,
            preserved_non_text_tokens: Some(retained_non_text_tokens as u64),
            bounded_model_output: Arc::new(rendered),
            complete: canonical.complete,
            projection_eligible: true,
            proof_identity: None,
            supersession_identity,
            consumed_by_generation: None,
            derived: Default::default(),
        }),
        projected_tokens,
        canonical_bytes: canonical.exact_bytes,
        canonical_tokens: canonical.approximate_tokens,
        canonical_sha256,
        model_bytes,
        artifact_created,
        artifact_reused: !artifact_created,
        projection_truncated,
        omitted_sections: omitted_section_count,
        deterministic_continuation_receipt,
        deterministic_continuation_content,
        source_dependencies,
        applied_token_limit: total_applied_token_limit,
        cell_token_limit,
        response_non_text_tokens: retained_non_text_tokens,
        response_non_text_bytes: retained_non_text_bytes,
    })
}
