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
mod source_dependencies;
mod cell_paging;
mod response_text;
mod canonical_storage;
mod recovery_notice;
mod envelope_draft;
mod inline_carrier;
mod typed_fit;
mod limits;

use std::sync::Arc;
use codex_protocol::models::ResponseInputItem;
use crate::tool_history::AUTHORIZED_REQUEST_PREFIX;
use codex_tools::CanonicalToolResult;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputProjectionFragment;
use codex_tools::ToolOutputProjectionJsonPointer;
use codex_tools::ToolOutputProjectionRange;
use codex_utils_output_truncation::approx_token_count;
use serde_json::Value;

pub(super) use admission::admission_tracking_enabled;
pub(crate) use crate::tools::registry::output_projection::source_dependencies::precomputed_projection_source_dependencies;
pub(super) use admission::projection_admission_required;
pub(super) use admission::projection_is_provider_visible;
pub(crate) use crate::tools::registry::output_projection::source_dependencies::with_precomputed_projection_source_dependencies;
pub(super) use admission::prepare_model_projection;
use crate::tools::registry::output_projection::cell_paging::cell_recovery_pages;
pub(super) use crate::tools::registry::output_projection::response_text::preserved_non_text_content;
use crate::tools::registry::output_projection::response_text::projected_response_item;
use rendering::refresh_omitted_sections;
use canonical_storage::persist_canonical;
use recovery_notice::ProducerPacket;
use recovery_notice::overflow_notice;
use crate::tools::registry::output_projection::cell_paging::CellGap;
use crate::tools::registry::output_projection::envelope_draft::EnvelopeDraft;
use crate::tools::registry::output_projection::inline_carrier::InlineCarrier;
use crate::tools::registry::output_projection::inline_carrier::fit_inline_carrier;
use crate::tools::registry::output_projection::typed_fit::RetainedCanonical;
use crate::tools::registry::output_projection::typed_fit::TypedSelection;
use crate::tools::registry::output_projection::typed_fit::fit_typed_projection;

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

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum ProjectionSelectionMode {
    TypedFragments,
    InlineContinuationCarrier,
    GenericFallback,
}

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum ProjectionRecoveryScope {
    OmittedOutput,
    PrefixDiscovery,
    FullOutput,
    CanonicalResult,
    OmittedSections,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ProjectionSelectionFacts {
    mode: ProjectionSelectionMode,
    available_fragments: usize,
    selected_fragments: usize,
    exact_duplicates_removed: usize,
    selected_ids: Vec<String>,
    omitted_inline_ids: Vec<String>,
    partial_ids: Vec<String>,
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
    let persisted_artifact = persist_canonical(
        &essential_inline,
        &origin_call_id,
        &codex_home,
        &thread_id,
        &canonical,
        canonical_artifact_required,
        recovery_owner,
        materialization,
    )
    .await;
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
    let outcome = outcome.projection_label();
    // Inline and artifact-backed projections expose the same selection facts.
    let draft = EnvelopeDraft {
        selection_facts: &selection_facts,
        origin_call_id: &origin_call_id,
        preserved_content: &preserved_content,
        tool_name: &tool_name,
        outcome,
        canonical: &canonical,
    };
    let gap = CellGap {
        visible_output_truncated,
        pages: cell_pages,
        missing_selector,
        canonical_bytes: canonical.exact_bytes,
    };
    let inline_carrier = materialization == ProjectionMaterialization::InlineCarrier;
    if inline_carrier {
        let artifact_id = persisted_artifact.as_ref().map(|(_, id, _)| id.clone());
        if let InlineCarrier::Fits(bounded) = fit_inline_carrier(
            &draft,
            &essential_inline,
            &original_output_text,
            artifact_id,
            &gap,
            applied_token_limit,
            cell_token_limit,
        )? {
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
    let packet = ProducerPacket::new(&original_output_text, &essential_inline, cell_token_limit);
    let Some((artifact, artifact_id, artifact_created)) = persisted_artifact else {
        if materialization == ProjectionMaterialization::CanonicalArtifact
            && !(essential_inline.get("raw_output_artifact_id").and_then(Value::as_str).is_some()
                && approx_token_count(&original_output_text).saturating_add(non_text_tokens)
                    <= total_applied_token_limit)
        {
            return None;
        }
        let text = if visible_output_truncated {
            packet.without_artifact()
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
        return Some(ModelToolProjection {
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
        });
    };
    let supersession_identity = invocation_sha256.map(|invocation_sha256| {
        format!(
            "{AUTHORIZED_REQUEST_PREFIX}{tool_name}:{invocation_sha256}:{}",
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
        let (original_response, original_output_text, deferred_cell_recovery) = if visible_output_truncated {
            let (text, deferred_cell_recovery) = packet.with_artifact(
                &artifact_id,
                &gap,
                essential_inline.get("nested_result_directory"),
                &origin_call_id,
                live_code_mode_output,
            )?;
            (
                projected_response_item(original_response, text.clone(), true),
                text,
                deferred_cell_recovery,
            )
        } else {
            (original_response, original_output_text, None)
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
    let mut envelope = draft.new_envelope(&essential_inline, "", Some(artifact_id.clone()));
    envelope.result["artifact"] = serde_json::json!({
        "retained_bytes": artifact.retained_bytes,
        "complete": artifact.complete,
        "unavailable_ranges": artifact.unavailable_ranges,
        "error": artifact.error,
    });
    envelope.sections = canonical.sections.clone();
    refresh_omitted_sections(&mut envelope);
    let (bounded, drained_content, deterministic_continuation_receipt) = fit_typed_projection(
        envelope,
        TypedSelection {
            projected_text: &projected_text,
            fragments: &fragments,
            predetermined_ranges: &predetermined_ranges,
            predetermined_json_pointers: &predetermined_json_pointers,
        },
        RetainedCanonical {
            codex_home: &codex_home,
            thread_id: &thread_id,
            artifact_id: &artifact_id,
            canonical: &canonical,
        },
        applied_token_limit,
        preserved_content_start,
    )
    .await?;
    // Mandatory controls can exceed a soft request. A hard history cut
    // would corrupt their JSON and could falsely acknowledge a merged read.
    // Keep only a complete recovery identity when the carrier cannot fit.
    let (projection_truncated, bounded, drained_content, deterministic_continuation_receipt) =
        overflow_notice(
            direct_history_bytes,
            projection_truncated,
            &artifact_id,
            bounded,
            drained_content,
            deterministic_continuation_receipt,
        )?;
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
