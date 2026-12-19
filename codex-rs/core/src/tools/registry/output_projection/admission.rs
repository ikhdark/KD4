//! Decide which outputs need provider projection and reuse only the admitted source dependencies.

use std::sync::Arc;
use codex_protocol::models::ResponseInputItem;
use codex_tools::CanonicalToolResult;
use codex_tools::ToolName;
use codex_tools::ToolOutputDiagnosticClass;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputProjectionFragmentKind;
use codex_tools::ToolOutputProjectionMetadata;
use codex_utils_output_truncation::OutputDiagnosticClass;
use codex_utils_output_truncation::OutputOutcome;
use codex_utils_output_truncation::approx_token_count;
use codex_utils_output_truncation::resolve_projected_output_limits;
use serde_json::Value;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::flat_tool_name;
use crate::tools::handlers::ParsedFunctionArguments;
use crate::turn_timing::TurnTimingState;

use super::consolidated_history_output_text;
use super::fragments::canonical_projection_sections;
use super::fragments::distinct_fragment_bytes_exceed;
use super::fragments::full_typed_fragment_facts;
use super::fragments::select_typed_projection_fragments;
use super::generic_projection_is_exempt;
use super::history_output_text;
use super::ModelProjectionInput;
use super::projection_packet_token_limit;
use super::ProjectionMaterialization;
use super::ProjectionSelectionFacts;
use super::rendering::non_text_projection_byte_cost;
use super::rendering::non_text_projection_token_cost;
use super::rendering::preserved_non_text_content;
use super::rendering::projected_response_item;
use super::super::AnyToolResult;
use super::super::authorized_tool_invocation_sha256;
use super::super::UnavailableModelProjectionOutput;

tokio::task_local! {
    static PRECOMPUTED_PROJECTION_SOURCE_DEPENDENCIES:
        std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>;
}

pub(crate) async fn with_precomputed_projection_source_dependencies<F>(
    source_dependencies: Option<
        std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>,
    >,
    future: F,
) -> F::Output
where
    F: std::future::Future,
{
    match source_dependencies {
        Some(source_dependencies) => {
            PRECOMPUTED_PROJECTION_SOURCE_DEPENDENCIES
                .scope(source_dependencies, future)
                .await
        }
        None => future.await,
    }
}

pub(crate) fn precomputed_projection_source_dependencies()
-> Option<std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>> {
    PRECOMPUTED_PROJECTION_SOURCE_DEPENDENCIES
        .try_with(Clone::clone)
        .ok()
}

pub(in crate::tools::registry) fn projection_is_provider_visible(source: &ToolCallSource) -> bool {
    matches!(source, ToolCallSource::Direct)
}

pub(in crate::tools::registry) fn admission_tracking_enabled(source: &ToolCallSource, configured: bool) -> bool {
    configured && projection_is_provider_visible(source)
}

pub(in crate::tools::registry) fn projection_admission_required(
    source: &ToolCallSource,
    tool_name: &ToolName,
    force_inline_carrier: bool,
) -> bool {
    projection_is_provider_visible(source)
        && (crate::tools::code_mode::is_orchestration_tool_name(tool_name)
            || !generic_projection_is_exempt(tool_name, force_inline_carrier))
}

/// Admission-only outputs below this size stay inline. A completed-tool
/// history receipt is not materially smaller than the output it would replace,
/// so a durable artifact there only adds I/O and misleading artifact counts.
const LAZY_CANONICAL_ARTIFACT_MIN_BYTES: u64 = 4 * 1024;

pub(super) fn admission_only_artifact_is_profitable(canonical: &CanonicalToolResult) -> bool {
    !canonical.complete || canonical.exact_bytes >= LAZY_CANONICAL_ARTIFACT_MIN_BYTES
}

async fn resolve_projection_source_dependencies<F>(
    turn_timing_state: &Arc<TurnTimingState>,
    authoritative_override: Option<
        std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>,
    >,
    precomputed: Option<std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>>,
    fallback: F,
) -> std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>
where
    F: FnOnce() -> std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>,
{
    if let Some(source_dependencies) = authoritative_override {
        // A PreToolUse rewrite invalidates analysis of the original payload.
        // Count the final-payload analysis as fallback work even though it was
        // performed immediately after rebuilding the invocation.
        turn_timing_state
            .record_projection_source_dependencies_fallback_async()
            .await;
        return source_dependencies;
    }
    match precomputed {
        Some(source_dependencies) => {
            turn_timing_state
                .record_projection_source_dependencies_reuse_async()
                .await;
            source_dependencies
        }
        None => {
            turn_timing_state
                .record_projection_source_dependencies_fallback_async()
                .await;
            fallback()
        }
    }
}

pub(in crate::tools::registry) async fn prepare_model_projection(
    invocation: &ToolInvocation,
    result: &mut AnyToolResult,
    parsed_function_arguments: Option<&ParsedFunctionArguments>,
    source_dependencies_override: Option<
        &std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>,
    >,
    force_inline_carrier: bool,
    track_for_admission: bool,
) -> Option<ModelProjectionInput> {
    // JS consumes the native nested result, not this hidden projection. Its
    // outer cell and nested-evidence owner retain the actually visible packet.
    if !projection_is_provider_visible(&invocation.source)
        && !force_inline_carrier
        && !result.result.requires_canonical_artifact()
    {
        return None;
    }
    // Exact artifact reads are already bounded and must never recursively spill.
    // Code mode also performs its own coherent outer projection after merging
    // native nested results. Keep the first `exec`/`wait` result byte-for-byte
    // provider-visible, but admit it to completed-tool history so later
    // generations can replace consumed output with an exact-artifact receipt.
    // A clean cell can already carry all of its recovery receipts. Follow
    // the admission owner's identity check: only a pending payload requires
    // a merge carrier, not custody awaiting acknowledgment.
    let force_inline_carrier = force_inline_carrier && {
        let carried = result.deterministic_continuation_receipts().iter()
            .filter_map(|receipt| receipt.runtime_identity())
            .collect::<std::collections::HashSet<_>>();
        carried.is_empty() || result.deterministic_continuation_owner_key().is_none_or(|key| {
            invocation.session.services.code_mode_service
                .owner_drained_continuation_snapshot(&key)
                .iter()
                .any(|pending| pending.receipt.runtime_identity()
                    .is_none_or(|identity| !carried.contains(&identity)))
        })
    };
    let admit_code_mode_output =
        crate::tools::code_mode::is_orchestration_tool_name(&invocation.tool_name)
            && !force_inline_carrier
            && track_for_admission;
    if generic_projection_is_exempt(&invocation.tool_name, force_inline_carrier)
        && !admit_code_mode_output
    {
        return None;
    }

    let (mut original_response, producer_metadata) = result
        .result
        .to_response_item_with_projection_metadata(&result.call_id, &result.payload);
    let preserved_content = preserved_non_text_content(&original_response);
    let using_admission_fallback = producer_metadata.is_none();
    let mut metadata = producer_metadata.or_else(|| {
        track_for_admission.then(|| {
            admission_fallback_metadata(&original_response, result.result.outcome_for_logging())
        })?
    })?;
    // A yielded cell still owns a live handle that the model may need on the
    // next generation. Only terminal code-mode output is safe to retire.
    let has_running_nested_command = metadata
        .essential_inline
        .get("nested_commands")
        .and_then(Value::as_array)
        .is_some_and(|states| {
            states
                .iter()
                .any(crate::tools::code_mode::command_owns_work)
        });
    let live_code_mode_output = admit_code_mode_output
        && (metadata.outcome == ToolOutputOutcome::Yielded || has_running_nested_command);
    if live_code_mode_output
        && metadata.essential_inline
            .get(crate::tools::code_mode::VISIBLE_OUTPUT_TRUNCATED_KEY)
            != Some(&Value::Bool(true))
    {
        return None;
    }
    let joined_spillable_text =
        (metadata.spillable_text.len() > 1).then(|| metadata.spillable_text.join("\n"));
    let spillable_text = joined_spillable_text
        .as_deref()
        .or_else(|| metadata.spillable_text.first().map(AsRef::as_ref))
        .unwrap_or_default();
    if spillable_text.is_empty() && preserved_content.is_empty() && metadata.fragments.is_empty() {
        return None;
    }
    let outcome = match metadata.outcome {
        ToolOutputOutcome::Success => OutputOutcome::Success,
        ToolOutputOutcome::Failure => OutputOutcome::Failure,
        ToolOutputOutcome::TimedOut => OutputOutcome::TimedOut,
        ToolOutputOutcome::Yielded => OutputOutcome::Success,
        ToolOutputOutcome::Skipped => OutputOutcome::Skipped,
    };
    let diagnostic_class = match metadata.diagnostic_class {
        ToolOutputDiagnosticClass::Normal => OutputDiagnosticClass::Normal,
        ToolOutputDiagnosticClass::HighSignal => OutputDiagnosticClass::HighSignal,
    };
    let requested_limit = metadata.requested_limit;
    // A cell's producer limit is a soft text request. Recovery controls
    // also need the same configured/context ceiling as the exec or wait.
    let cell_token_limit = if force_inline_carrier || admit_code_mode_output {
        let maximum = codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL;
        let configured = invocation.step_context.turn.config.tool_output_token_limit.unwrap_or(maximum);
        Some(invocation.step_context.model_output_token_limit(&invocation.session, maximum.min(configured)).await)
    } else {
        None
    };
    let hard_limit = if admit_code_mode_output || force_inline_carrier {
        invocation.step_context.model_output_token_limit(&invocation.session, 8_000).await
    } else {
        crate::tools::context::direct_projection_limit(invocation).await
    };
    let limits =
        resolve_projected_output_limits(requested_limit, outcome, diagnostic_class, hard_limit);
    // This pass only decides whether canonical recovery is needed. The actual
    // projection is rendered below; constructing and discarding a truncated
    // copy here repeats the most expensive work on oversized results.
    let exceeds_limit =
        codex_utils_string::approx_token_count_exceeds(spillable_text, limits.applied_limit);
    let non_text_tokens = non_text_projection_token_cost(&preserved_content);
    // Truncation already proves the canonical text exceeds the applied budget.
    // Avoid a second full-buffer token scan on the large-output path; the
    // canonical producer remains the accounting source for the artifact.
    let model_output_tokens = if exceeds_limit {
        limits.applied_limit.saturating_add(1)
    } else {
        approx_token_count(spillable_text)
    }
    .saturating_add(non_text_tokens);
    let projection_truncated = exceeds_limit || model_output_tokens > limits.applied_limit;
    if !result.result.allows_generic_artifact_retention() {
        if projection_truncated {
            let model_visible = FunctionToolOutput::from_text(
                "Private tool execution completed, but result delivery is unavailable at this size. No generic recovery artifact was created. Use a narrower read, line/character range, or search; do not repeat a mutation merely to recover its response.".to_string(),
                Some(result.success_for_logging()),
            );
            let original = std::mem::replace(
                &mut result.result,
                Box::new(FunctionToolOutput::from_text(String::new(), None)),
            );
            result.result = Box::new(UnavailableModelProjectionOutput {
                original,
                model_visible,
            });
        }
        // Do not admit even fitting private attachments into completed-tool
        // recovery storage. Their producer-owned canonical packet is not a
        // grant of access to code mode or generic read_tool_output.
        return None;
    }
    // Preset selectors describe how to recover omitted evidence; they do not
    // establish that anything was omitted. Projecting a fitting result solely
    // for these hints needlessly reads its artifact and, in code mode, merges
    // recovered excerpts alongside the complete native result printed by JS.
    let needs_canonical_artifact = result.result.requires_canonical_artifact()
        || projection_truncated
        || metadata
            .essential_inline
            .get(crate::tools::code_mode::VISIBLE_OUTPUT_TRUNCATED_KEY)
            == Some(&Value::Bool(true));
    let retain_for_history = track_for_admission
        && invocation
            .step_context
            .turn
            .config
            .completed_tool_history_projection;
    if !needs_canonical_artifact && !force_inline_carrier && !retain_for_history {
        return None;
    }
    let materialization = if force_inline_carrier {
        ProjectionMaterialization::InlineCarrier
    } else if admit_code_mode_output {
        ProjectionMaterialization::AdmissionOnly
    } else if needs_canonical_artifact {
        ProjectionMaterialization::CanonicalArtifact
    } else {
        ProjectionMaterialization::AdmissionOnly
    };
    // A diagnostic explicitly carried under its own essential key is
    // already present even at the smallest budget. Don't print or charge
    // it again at the expense of distinct diagnostics and output.
    if materialization == ProjectionMaterialization::CanonicalArtifact
        && metadata.fragments.iter().any(|fragment| {
            fragment.kind != ToolOutputProjectionFragmentKind::ErrorOrDiagnostic
        })
    {
        let essential = &metadata.essential_inline;
        metadata.fragments.retain(|fragment| {
            fragment.kind != ToolOutputProjectionFragmentKind::ErrorOrDiagnostic
                || !fragment.id.as_deref().is_some_and(|id| {
                    matches!(id, "repair_notice" | "output_decoding_notice")
                        && essential.get(id).and_then(Value::as_str) == Some(fragment.text.as_ref())
                })
        });
    }
    // An owner result is the last host boundary for deterministic nested
    // continuations. Give that coherent packet the full model-safe budget so
    // retained continuation evidence is merged before the model is sampled
    // again. Ordinary per-result projection limits apply only after this
    // generation-level packet has been formed.
    let applied_token_limit = projection_packet_token_limit(
        force_inline_carrier,
        limits.applied_limit,
        limits.hard_limit,
    );
    let mut typed_projection_bounded = false;
    let (typed_projected_text, selection_facts) =
        if materialization == ProjectionMaterialization::InlineCarrier {
            (
                None,
                ProjectionSelectionFacts {
                    mode: "inline_continuation_carrier",
                    available_fragments: metadata.fragments.len(),
                    selected_fragments: metadata.fragments.len(),
                    exact_duplicates_removed: 0,
                    selected_ids: metadata
                        .fragments
                        .iter()
                        .filter_map(|fragment| fragment.id.clone())
                        .collect(),
                    omitted_inline_ids: Vec::new(),
                    partial_ids: Vec::new(),
                },
            )
        } else if metadata.fragments.is_empty() {
            (
                None,
                ProjectionSelectionFacts {
                    mode: "generic_fallback",
                    available_fragments: 0,
                    selected_fragments: 0,
                    exact_duplicates_removed: 0,
                    selected_ids: Vec::new(),
                    omitted_inline_ids: Vec::new(),
                    partial_ids: Vec::new(),
                },
            )
        } else if materialization == ProjectionMaterialization::AdmissionOnly {
            // Admission delivers the producer's packet. Only its directory
            // uses the deduplicated fragment identities, never rendered text.
            (None, full_typed_fragment_facts(&metadata.fragments))
        } else {
            // If distinct raw fragment bytes alone exceed the carrier
            // ceiling, a full rendered candidate cannot fit even before its
            // headings and envelope. Avoid materializing it; the serializer
            // can still refit directly from the original fragments.
            typed_projection_bounded =
                distinct_fragment_bytes_exceed(&metadata.fragments, applied_token_limit);
            let ceiling = if typed_projection_bounded { applied_token_limit } else { usize::MAX };
            let (text, facts) = select_typed_projection_fragments(&metadata.fragments, ceiling);
            (Some(text), facts)
        };
    let projection_truncated = projection_truncated || typed_projection_bounded;

    let mut canonical = result
        .result
        .canonical_result(&result.payload)
        .or_else(|| {
            using_admission_fallback.then(|| {
                admission_fallback_canonical_result(
                    spillable_text,
                    &preserved_content,
                    result.result.code_mode_result(&result.payload),
                )
            })
        })?;
    let original_output_text = if materialization == ProjectionMaterialization::AdmissionOnly {
        let (normalized_response, text) = normalize_admission_response(original_response)?;
        original_response = normalized_response;
        text
    } else {
        history_output_text(&original_response)
            .unwrap_or_else(|| consolidated_history_output_text(&original_response))
    };
    canonical.sections = if materialization == ProjectionMaterialization::InlineCarrier {
        Vec::new()
    } else {
        canonical_projection_sections(
            &canonical,
            &metadata.fragments,
            &selection_facts,
            &metadata.predetermined_ranges,
            &metadata.predetermined_json_pointers,
        )
    };
    let validation_material = metadata.fragments.iter().any(|fragment| {
        fragment.kind == ToolOutputProjectionFragmentKind::ValidationFailureOrFinalSummary
    });
    let semantic_class = if validation_material {
        "validation"
    } else {
        match metadata.outcome {
            ToolOutputOutcome::Failure => "tool_failure",
            ToolOutputOutcome::TimedOut => "tool_timeout",
            ToolOutputOutcome::Success
            | ToolOutputOutcome::Yielded
            | ToolOutputOutcome::Skipped => "tool_output",
        }
    };
    let native_cwd = crate::tools::parallel::native_workspace_analysis_cwd(
        &invocation.step_context, &invocation.payload,
    );
    let source_dependencies = resolve_projection_source_dependencies(
        &invocation.step_context.turn.turn_timing_state,
        source_dependencies_override.cloned(),
        precomputed_projection_source_dependencies(),
        || {
            crate::tool_history::source_dependencies_for_tool_call_with_parsed_arguments(
                flat_tool_name(&invocation.tool_name).as_ref(),
                &invocation.payload,
                parsed_function_arguments.and_then(|parsed| parsed.value().ok()),
                native_cwd.as_ref()
                    .unwrap_or(&invocation.step_context.turn.config.cwd).as_path(),
                native_cwd.is_some(),
            )
        },
    )
    .await;
    let original_output_sha256 = crate::tool_history::sha256(original_output_text.as_bytes());
    let original_output_tokens = if exceeds_limit {
        canonical
            .approximate_tokens
            .saturating_add(non_text_tokens as u64)
    } else {
        model_output_tokens as u64
    };
    let invocation_sha256 = authorized_tool_invocation_sha256(
        &invocation.step_context.turn,
        &invocation.payload,
        parsed_function_arguments,
    );
    let recovery_owner = (live_code_mode_output || (force_inline_carrier && metadata.essential_inline
        .get(crate::tools::code_mode::VISIBLE_OUTPUT_TRUNCATED_KEY) == Some(&Value::Bool(true))))
        .then(|| Arc::clone(&invocation.session));
    Some(ModelProjectionInput {
        fragments: metadata.fragments,
        outcome: metadata.outcome,
        essential_inline: metadata.essential_inline,
        origin_call_id: result.call_id.clone(),
        selection_facts,
        applied_token_limit,
        cell_token_limit,
        direct_history_bytes: {
            let policy: codex_protocol::protocol::TruncationPolicy = invocation.step_context.turn.model_info.truncation_policy.into();
            policy.byte_budget()
        },
        projected_text: if materialization != ProjectionMaterialization::CanonicalArtifact {
            String::new()
        } else {
            typed_projected_text.unwrap_or_else(|| {
                joined_spillable_text.unwrap_or_else(|| {
                    metadata.spillable_text.into_iter().next().map(|text| text.to_string()).unwrap_or_default()
                })
            })
        },
        non_text_tokens,
        non_text_bytes: non_text_projection_byte_cost(&preserved_content),
        preserved_content,
        codex_home: invocation.step_context.turn.config.codex_home.to_path_buf(),
        thread_id: invocation.session.thread_id.to_string(),
        tool_name: flat_tool_name(&invocation.tool_name).into_owned(),
        canonical,
        original_output_sha256,
        original_output_tokens,
        original_output_text,
        invocation_sha256,
        semantic_class: semantic_class.to_string(),
        source_dependencies,
        projection_truncated,
        canonical_artifact_required: needs_canonical_artifact,
        live_code_mode_output,
        recovery_owner,
        predetermined_ranges: metadata.predetermined_ranges,
        predetermined_json_pointers: metadata.predetermined_json_pointers,
        original_response,
        materialization,
    })
}

fn admission_fallback_metadata(
    response: &ResponseInputItem,
    outcome: ToolOutputOutcome,
) -> Option<ToolOutputProjectionMetadata> {
    match response {
        ResponseInputItem::FunctionCallOutput { .. }
        | ResponseInputItem::CustomToolCallOutput { .. }
        | ResponseInputItem::McpToolCallOutput { .. } => {}
        ResponseInputItem::Message { .. } | ResponseInputItem::ToolSearchOutput { .. } => {
            return None;
        }
    }
    let spillable_text = consolidated_history_output_text(response);
    if spillable_text.is_empty() && preserved_non_text_content(response).is_empty() {
        return None;
    }
    Some(ToolOutputProjectionMetadata {
        outcome,
        diagnostic_class: ToolOutputDiagnosticClass::Normal,
        fragments: Vec::new(),
        spillable_text: vec![spillable_text.into()],
        essential_inline: serde_json::json!({}),
        requested_limit: None,
        predetermined_ranges: Vec::new(),
        predetermined_json_pointers: Vec::new(),
    })
}

fn admission_fallback_canonical_result(
    spillable_text: &str,
    preserved_content: &[Value],
    code_mode_result: Value,
) -> CanonicalToolResult {
    if preserved_content.is_empty() {
        CanonicalToolResult::text(spillable_text)
    } else {
        CanonicalToolResult::json(code_mode_result)
    }
}

fn normalize_admission_response(
    original: ResponseInputItem,
) -> Option<(ResponseInputItem, String)> {
    if let Some(text) = history_output_text(&original) {
        return Some((original, text));
    }
    let text = consolidated_history_output_text(&original);
    // Media-bearing packets must retain text/image positions at admission.
    // Their later retirement already checks for non-text siblings.
    if !preserved_non_text_content(&original).is_empty() {
        return Some((original, text));
    }
    let normalized =
        projected_response_item(original, text, /*preserve_non_text_content*/ true);
    history_output_text(&normalized).map(|normalized_text| (normalized, normalized_text))
}
