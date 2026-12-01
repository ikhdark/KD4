//! Request diagnostics and attribution; never authorizes provider-held history reuse.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io::Read;
use std::io::Write;
use std::sync::Arc;

use bytes::Bytes;
use codex_api::ResponsesApiRequest;
use codex_conversation::context::PromptContextBreakdown;
use codex_conversation::context::PromptContextCategory;
use codex_conversation::context::PromptContextMeasurement;
use codex_conversation::context::PromptProvenanceSidecar;
use codex_conversation::stable_context::StableContextManifest;
use codex_otel::ModelAttemptOutcome;
use codex_otel::ModelAttemptProviderBaseline;
use codex_otel::ModelToolResultTelemetry;
use codex_otel::ModelToolSchemaTelemetry;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TurnTimingRequestTokenCategories;
use codex_protocol::protocol::TurnTimingTokenCategoryBasis;
use codex_turn_timing::TurnTimingState;
use codex_utils_string::approx_tokens_from_byte_count;
use serde::Deserialize;
use serde_json::value::RawValue;
use sha2::Digest;
use sha2::Sha256;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::warn;

use crate::client_common::Prompt;
use crate::client_common::ResponseAttemptIdentity;

/// Independent component serialization adds small JSON wrappers that are represented as envelope
/// overhead in the final request. This is a diagnostic bound, not a request-building requirement.
const MODEL_ATTEMPT_RECONCILIATION_TOLERANCE_BYTES: i64 = 256;
pub(super) const MATCHED_TASK_CACHE_COVERAGE_BASELINE_BPS: u64 = 8_500;

fn embedded_base_index(request: &ResponsesApiRequest, base: &str) -> Option<usize> {
    if base.is_empty() || !request.instructions.is_empty() {
        return None;
    }
    request
        .input
        .prepended_items()
        .iter()
        .position(|item| {
            matches!(item, ResponseItem::Message { role, content, .. }
                if role == "developer" && matches!(content.as_slice(),
                    [ContentItem::InputText { text }] if text == base))
        })
        .map(|index| request.input.prepended_wire_index(index))
}

#[derive(Debug, Clone, Default)]
pub(super) struct ModelRequestMeasurements {
    pub(super) tool_token_count: i64,
    pub(super) wire_request_bytes: u64,
    pub(super) logical_request_bytes: u64,
    pub(super) base_instructions_bytes: u64,
    pub(super) tool_schemas_bytes: u64,
    pub(super) conversation_history_bytes: u64,
    pub(super) current_input_bytes: u64,
    pub(super) repository_context_bytes: u64,
    pub(super) skills_bytes: u64,
    pub(super) other_injected_context_bytes: u64,
    pub(super) envelope_overhead_bytes: u64,
    pub(super) reconciliation_residual_bytes: i64,
    pub(super) prompt_context_categories: Vec<PromptContextMeasurement>,
    pub(super) tool_schema_breakdown: Vec<ModelToolSchemaTelemetry>,
    pub(super) tool_result_attribution: Vec<ModelToolResultTelemetry>,
    pub(super) full_prompt_estimated_tokens: u64,
    reusable_prompt_estimated_tokens: Option<u64>,
    pub(super) fixed_prefix_reuse_eligible: bool,
    /// True once a previous request baseline existed for comparison, so an
    /// ineligible first request is not reported as changed categories.
    pub(super) prompt_context_baseline_compared: bool,
    pub(super) stable_context_manifest: StableContextManifest,
    pub(super) logical_context_tokens: i64,
    pub(super) active_component_bytes: u64,
    pub(super) local_constructed_bytes: u64,
    pub(super) local_reused_bytes: u64,
    pub(super) local_component_reuse_count: u64,
    pub(super) baseline_generation: Option<u64>,
    pub(super) provider_baseline: ModelAttemptProviderBaseline,
    pub(super) previous_response_id_present: bool,
    pub(super) local_projection_policy_active: bool,
    /// Digest of each input item in the request that was actually sent, in
    /// order, after projection and normalization.
    ///
    /// The whole-history digest changes on every request by design, so it
    /// cannot tell an append from a rewrite. Per-item digests can.
    input_item_digests: Vec<[u8; 32]>,
    pub(super) fixed_prefix_item_count: usize,
    /// Digests of the dispatched request settings; absent when the
    /// dispatched bytes were unavailable.
    request_setting_digests: Option<RequestSettingDigests>,
    /// Known non-routing settings whose dispatched value differs from the predecessor.
    pub(super) changed_request_settings: Vec<&'static str>,
    /// Includes removals, redacted routing changes, and unavailable settings.
    fixed_prefix_change_reasons: Vec<String>,
    /// Filled by comparison against the preceding request; absent on the first.
    pub(super) history_divergence: Option<HistoryPrefixDivergence>,
    /// Representation selected at dispatch, not inferred from the manifest.
    pub(super) selected_representation: Option<SelectedInputRepresentation>,
}

/// How this request's input prefix relates to the preceding request's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HistoryPrefixDivergence {
    pub(super) items_previous: u32,
    pub(super) prefix_items_reused: u32,
    pub(super) first_divergent_index: u32,
}

/// Compares two ordered input digests.
///
/// `prefix_items_reused == items_previous` means the request only appended, so
/// the provider's prefix cache could still apply. A smaller value locates the
/// index at which the prefix was rewritten or truncated.
fn prefix_divergence(previous: &[[u8; 32]], current: &[[u8; 32]]) -> HistoryPrefixDivergence {
    let reused = previous
        .iter()
        .zip(current)
        .take_while(|(previous, current)| previous == current)
        .count();
    let reused = u32::try_from(reused).unwrap_or(u32::MAX);
    HistoryPrefixDivergence {
        items_previous: u32::try_from(previous.len()).unwrap_or(u32::MAX),
        prefix_items_reused: reused,
        // The first index that differs is exactly the length of the shared
        // prefix; when nothing differs it is one past the shared items.
        first_divergent_index: reused,
    }
}

/// Digests each input item of the request that is actually sent.
fn input_item_digests(
    input: &codex_api::ResponsesInput,
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<Vec<[u8; 32]>> {
    input
        .iter()
        .map(|item| {
            ensure_measurement_not_cancelled(cancellation)?;
            let mut writer = CancellableWriter::new(HashWriter(Sha256::new()), cancellation);
            serde_json::to_writer(&mut writer, item)?;
            Ok(writer.inner.0.finalize().into())
        })
        .collect()
}

struct HashWriter(Sha256);

impl Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serialized_digest(
    bytes: &[u8],
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<[u8; 32]> {
    ensure_measurement_not_cancelled(cancellation)?;
    let mut writer = CancellableWriter::new(HashWriter(Sha256::new()), cancellation);
    writer.write_all(bytes).map_err(serde_json::Error::io)?;
    Ok(writer.inner.0.finalize().into())
}

/// Request settings that shape the provider's rendered prompt or cache
/// routing. `instructions`, `tools`, and `input` already have category and
/// per-item digests; transport fields such as `client_metadata` change per
/// request by design and are excluded.
const REQUEST_SETTING_FIELDS: [&str; 6] = [
    "model",
    "reasoning",
    "text",
    "tool_choice",
    "parallel_tool_calls",
    "service_tier",
];

type RequestSettingDigests = [Option<[u8; 32]>; REQUEST_SETTING_FIELDS.len()];

/// Request sections rendered ahead of every input item, in wire order.
///
/// These are the only categories whose whole-request hash can invalidate the
/// provider's cached prefix on its own. Everything else reaches the model as
/// input items and is compared by per-item digest over the leading fixed run,
/// so it must not be blamed for a break. Reuse eligibility and the telemetry
/// that explains it share this list so they cannot diverge.
const ORDERED_FIXED_PREFIX_SECTIONS: [PromptContextCategory; 2] = [
    PromptContextCategory::BaseSystem,
    PromptContextCategory::ToolSchemas,
];

/// Reported when the leading fixed input items changed. The individual
/// categories inside that run are not separable by whole-request hash, so the
/// run is named as one cause rather than guessing a category.
const FIXED_PREFIX_ITEMS_CATEGORY: &str = "fixed_prefix_items";

type EncodedRequestFields<'a> = BTreeMap<&'a str, &'a RawValue>;

// Borrow ordinary bodies, but give large deserializations a cooperative
// reader. This still consumes the exact wire bytes and never uses a partial
// parse as a complete diagnostic.
const CANCELLABLE_PARSE_BYTES: usize = 512 * 1024;

struct MeasurementReader<'a> {
    bytes: &'a [u8],
    cancellation: &'a CancellationToken,
    until_checkpoint: usize,
}

impl Read for MeasurementReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.until_checkpoint == 0 {
            if self.cancellation.is_cancelled() {
                return Err(std::io::Error::other("request diagnostics cancelled"));
            }
            self.until_checkpoint = MEASUREMENT_CHUNK_BYTES;
        }
        let size = out.len().min(self.bytes.len()).min(self.until_checkpoint);
        let (head, tail) = self.bytes.split_at(size);
        out[..size].copy_from_slice(head);
        self.bytes = tail;
        self.until_checkpoint -= size;
        Ok(size)
    }
}

fn parse_large_json<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
    cancellation: &CancellationToken,
) -> serde_json::Result<T> {
    serde_json::from_reader(std::io::BufReader::with_capacity(
        MEASUREMENT_CHUNK_BYTES,
        MeasurementReader { bytes, cancellation, until_checkpoint: 0 },
    ))
}

struct MeasurementArray<'a> {
    borrowed: Vec<&'a RawValue>,
    owned: Vec<Box<RawValue>>,
}

impl<'a> MeasurementArray<'a> {
    fn parse(bytes: &'a [u8], cancellation: Option<&CancellationToken>) -> serde_json::Result<Self> {
        ensure_measurement_not_cancelled(cancellation)?;
        if bytes.len() >= CANCELLABLE_PARSE_BYTES && let Some(cancellation) = cancellation {
            return Ok(Self {
                borrowed: Vec::new(),
                owned: parse_large_json(bytes, cancellation)?,
            });
        }
        Ok(Self {
            borrowed: serde_json::from_slice(bytes)?,
            owned: Vec::new(),
        })
    }

    fn items(&self) -> Vec<&RawValue> {
        if self.owned.is_empty() {
            self.borrowed.clone()
        } else {
            self.owned.iter().map(Box::as_ref).collect()
        }
    }
}

/// Digests each request setting exactly as dispatched; an omitted setting has
/// no digest, unlike a setting explicitly serialized as null.
fn request_setting_digests(
    fields: &EncodedRequestFields<'_>,
    cancellation: &CancellationToken,
) -> serde_json::Result<RequestSettingDigests> {
    let mut digests = [None; REQUEST_SETTING_FIELDS.len()];
    for (digest, field) in digests.iter_mut().zip(REQUEST_SETTING_FIELDS) {
        if let Some(value) = fields.get(field) {
            *digest = Some(serialized_digest(value.get().as_bytes(), Some(cancellation))?);
        }
    }
    Ok(digests)
}

#[derive(Debug, Clone)]
pub(super) struct PromptContextBaseline {
    prompt_cache_key: Option<String>,
    request_setting_digests: Option<RequestSettingDigests>,
    category_hashes: BTreeMap<&'static str, [u8; 32]>,
    ordered_fixed_hashes: [Option<[u8; 32]>; ORDERED_FIXED_PREFIX_SECTIONS.len()],
    input_item_digests: Vec<[u8; 32]>,
    fixed_prefix_item_count: usize,
    full_prompt_estimated_tokens: u64,
}

/// Independent basis: compact JSON [instructions, input, tools, text], with
/// the published image policy. The full encoded path uses these same fields
/// directly; the logical serialization is only needed without a full body.
fn independent_logical_prompt_estimate(
    request: &ResponsesApiRequest,
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<u64> {
    let logical = serialize_cancellable(
        &(&request.instructions, &request.input, &request.tools, &request.text),
        cancellation,
    )?;
    ensure_measurement_not_cancelled(cancellation)?;
    Ok(codex_conversation::context::content_aware_serialized_tokens(&logical))
}

fn independent_encoded_prompt_estimate(
    fields: [&[u8]; 4],
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<u64> {
    // For ordinary text, the tuple costs five punctuation bytes and the
    // estimator is just serialized UTF-8 bytes / 4, rounded up. Only build the
    // independent tuple when the image-aware estimator may inspect its JSON.
    const IMAGE_MARKER: &[u8] = b"\"input_image\"";
    let mut has_image_marker = false;
    let mut bytes = 5_usize;
    for field in fields {
        bytes = bytes.saturating_add(field.len());
        if has_image_marker {
            continue;
        }
        for start in (0..field.len()).step_by(MEASUREMENT_CHUNK_BYTES) {
            ensure_measurement_not_cancelled(cancellation)?;
            let end = start
                .saturating_add(MEASUREMENT_CHUNK_BYTES + IMAGE_MARKER.len() - 1)
                .min(field.len());
            if field[start..end]
                .windows(IMAGE_MARKER.len())
                .any(|part| part == IMAGE_MARKER)
            {
                has_image_marker = true;
                break;
            }
        }
    }
    if !has_image_marker {
        return Ok(approx_tokens_from_byte_count(bytes));
    }
    let mut tuple = CancellableWriter::new(Vec::new(), cancellation);
    for (index, field) in fields.into_iter().enumerate() {
        tuple.write_all(if index == 0 { b"[" } else { b"," })
            .and_then(|()| tuple.write_all(field))
            .map_err(serde_json::Error::io)?;
    }
    tuple.write_all(b"]").map_err(serde_json::Error::io)?;
    ensure_measurement_not_cancelled(cancellation)?;
    Ok(codex_conversation::context::content_aware_serialized_tokens(&tuple.inner))
}

impl ModelRequestMeasurements {
    pub(super) async fn compare_after_predecessor(
        &mut self,
        predecessor: Option<oneshot::Receiver<Option<PromptContextBaseline>>>,
        initial_baseline: Option<PromptContextBaseline>,
        prompt_cache_key: Option<&str>,
    ) -> Option<PromptContextBaseline> {
        let mut baseline = match predecessor {
            Some(predecessor) => predecessor.await.unwrap_or(None),
            None => initial_baseline,
        };
        if self.prompt_context_categories.is_empty() {
            return None;
        }
        self.compare_and_remember_prompt_context(&mut baseline, prompt_cache_key);
        baseline
    }

    pub(super) fn tokens(&self, category: PromptContextCategory) -> u64 {
        self.prompt_context_categories
            .iter()
            .find(|measurement| measurement.category == category.as_str())
            .map_or(0, |measurement| measurement.estimated_tokens)
    }

    pub(super) fn logical_prompt_tokens(&self) -> u64 {
        self.prompt_context_categories
            .iter()
            .fold(0_u64, |total, measurement| {
                total.saturating_add(measurement.estimated_tokens)
            })
    }

    pub(super) fn producer_selected_context_tokens(&self) -> u64 {
        PromptContextCategory::ALL
            .into_iter()
            .filter(|category| category.is_producer_selected_context())
            .fold(0_u64, |total, category| {
                total.saturating_add(self.tokens(category))
            })
    }

    pub(super) fn density_bps(&self, numerator: u64) -> u32 {
        let logical_total = self.logical_prompt_tokens();
        if logical_total == 0 {
            return 0;
        }
        u32::try_from(
            numerator
                .saturating_mul(10_000)
                .checked_div(logical_total)
                .unwrap_or_default(),
        )
        .unwrap_or(10_000)
        .min(10_000)
    }

    pub(super) fn request_token_categories(&self) -> TurnTimingRequestTokenCategories {
        let tool_outputs = self.prompt_context_categories.iter().find(|measurement| {
            measurement.category == PromptContextCategory::ToolOutputs.as_str()
        });
        let other_injected_context = [
            PromptContextCategory::AgentRole,
            PromptContextCategory::Plugins,
            PromptContextCategory::PluginCatalog,
            PromptContextCategory::AppDesktop,
            PromptContextCategory::Collaboration,
            PromptContextCategory::EnvironmentPermissions,
            PromptContextCategory::OtherInjected,
        ]
        .into_iter()
        .fold(0_u64, |total, category| {
            total.saturating_add(self.tokens(category))
        });
        let logical_total = self.logical_prompt_tokens();
        let repeated_unchanged_context = self
            .prompt_context_categories
            .iter()
            .filter(|measurement| measurement.unchanged_from_previous_request)
            .fold(0_u64, |total, measurement| {
                total.saturating_add(measurement.estimated_tokens)
            });

        TurnTimingRequestTokenCategories {
            prompt_section_sha256: self
                .prompt_context_categories
                .iter()
                .map(|section| (section.category.to_string(), section.sha256.clone()))
                .collect(),
            accounting_basis: TurnTimingTokenCategoryBasis::FullLogicalPrompt,
            base_instructions: self.tokens(PromptContextCategory::BaseSystem),
            tool_schemas: self
                .tokens(PromptContextCategory::ToolSchemas)
                .saturating_add(self.tokens(PromptContextCategory::DiscoveredToolSchemas)),
            // Compatibility total: tool results are attributed separately by
            // name in the categories, but remain conversation history here.
            conversation_history: self
                .tokens(PromptContextCategory::History)
                .saturating_add(self.tokens(PromptContextCategory::ToolOutputs)),
            tool_output_serialized_bytes: tool_outputs.map(|measurement| measurement.serialized_bytes),
            tool_output_tokens_estimate: tool_outputs.map(|measurement| measurement.estimated_tokens),
            current_input: self.tokens(PromptContextCategory::TaskInput),
            repository_context: self.tokens(PromptContextCategory::Repository),
            skills: self
                .tokens(PromptContextCategory::Skills)
                .saturating_add(self.tokens(PromptContextCategory::SkillCatalog)),
            other_injected_context,
            logical_total,
            local_input_estimate: self.full_prompt_estimated_tokens,
            local_reconciliation_residual: signed_difference(
                self.full_prompt_estimated_tokens,
                logical_total,
            ),
            provider_input_tokens: None,
            provider_reconciliation_residual: None,
            repeated_unchanged_context,
            fixed_prefix_changed_categories: self.fixed_prefix_change_reasons.clone(),
            history_items_previous: self
                .history_divergence
                .map(|divergence| divergence.items_previous),
            history_prefix_items_reused: self
                .history_divergence
                .map(|divergence| divergence.prefix_items_reused),
            history_first_divergent_index: self
                .history_divergence
                .map(|divergence| divergence.first_divergent_index),
            // No aggregate tool-output budget runs; the fields stay for the wire schema.
            tool_output_budget_drop_count: 0,
            tool_output_budget_dropped_token_count: 0,
        }
    }

    fn for_responses_request_cancellable(
        request: &ResponsesApiRequest,
        provenance: &PromptProvenanceSidecar,
        base_instructions: &str,
        cancellation: Option<&CancellationToken>,
        logical_request_bytes: Option<u64>,
    ) -> serde_json::Result<Self> {
        ensure_measurement_not_cancelled(cancellation)?;
        let logical_request_bytes = match logical_request_bytes {
            Some(bytes) => bytes,
            None => serialized_len_cancellable(request, cancellation)?,
        };
        ensure_measurement_not_cancelled(cancellation)?;
        let items = request.input.iter().collect::<Vec<_>>();
        let mut context = PromptContextBreakdown::from_response_items_with_checkpoint(
            &items,
            provenance,
            embedded_base_index(request, base_instructions),
            &|| ensure_measurement_not_cancelled(cancellation),
        )?;
        ensure_measurement_not_cancelled(cancellation)?;
        if !request.instructions.is_empty() {
            context.record_serialized(
                PromptContextCategory::BaseSystem,
                &serialize_cancellable(&request.instructions, cancellation)?,
            );
        }
        let mut tool_schema_breakdown =
            measure_input_tool_schemas(&request.input, None, cancellation)?;
        if let Some(tools) = request.tools.as_deref() {
            for (index, tool) in tools.iter().enumerate() {
                ensure_measurement_not_cancelled(cancellation)?;
                let serialized_tool = serialize_cancellable(tool, cancellation)?;
                context.record_serialized(PromptContextCategory::ToolSchemas, &serialized_tool);
                tool_schema_breakdown.extend(measure_tool_schemas(
                    tool,
                    index,
                    &serialized_tool,
                    cancellation,
                )?);
            }
            context.record_sequence_envelope(
                PromptContextCategory::ToolSchemas,
                tools.len(),
                b"tool_schema_array_envelope",
            );
        }
        if let Some(text) = &request.text {
            context.record_serialized(
                PromptContextCategory::OtherInjected,
                &serialize_cancellable(text, cancellation)?,
            );
        }
        Self::from_context(
            logical_request_bytes,
            independent_logical_prompt_estimate(request, cancellation)?,
            context,
            tool_schema_breakdown,
            input_item_digests(&request.input, cancellation)?,
        )
    }

    fn for_responses_request_from_encoded_cancellable(
        request: &ResponsesApiRequest,
        provenance: &PromptProvenanceSidecar,
        base_instructions: &str,
        cancellation: Option<&CancellationToken>,
        fields: &EncodedRequestFields<'_>,
        input: &[&RawValue],
        logical_request_bytes: u64,
    ) -> serde_json::Result<Self> {
        fn field_bytes<'a>(fields: &EncodedRequestFields<'a>, field: &str) -> Option<&'a [u8]> {
            fields.get(field).map(|&value| value.get().as_bytes())
        }
        fn missing_field(field: &str) -> serde_json::Error {
            serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("encoded request omitted logical {field}"),
            ))
        }

        ensure_measurement_not_cancelled(cancellation)?;
        let input_bytes = field_bytes(fields, "input").ok_or_else(|| missing_field("input"))?;
        let tools_bytes = field_bytes(fields, "tools");
        let parsed_tools = tools_bytes
            .map(|bytes| MeasurementArray::parse(bytes, cancellation))
            .transpose()?;
        let encoded_tools = parsed_tools.as_ref().map(MeasurementArray::items);
        ensure_measurement_not_cancelled(cancellation)?;
        if input.len() != request.input.len()
            || encoded_tools.as_ref().map(Vec::len)
                != request.tools.as_deref().map(<[serde_json::Value]>::len)
        {
            return Err(serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "encoded full request does not match the logical input or tools",
            )));
        }
        let embedded_base_index = embedded_base_index(request, base_instructions);
        let items = request.input.iter().collect::<Vec<_>>();
        let mut context = PromptContextBreakdown::from_serialized_response_items_with_checkpoint(
            &items,
            input,
            provenance,
            embedded_base_index,
            &|| ensure_measurement_not_cancelled(cancellation),
        )?;
        ensure_measurement_not_cancelled(cancellation)?;
        let instructions = field_bytes(fields, "instructions");
        if !request.instructions.is_empty() {
            context.record_serialized(
                PromptContextCategory::BaseSystem,
                instructions.ok_or_else(|| missing_field("instructions"))?,
            );
        }
        let mut tool_schema_breakdown =
            measure_input_tool_schemas(&request.input, Some(input), cancellation)?;
        if let (Some(tools), Some(serialized_tools)) =
            (request.tools.as_deref(), encoded_tools.as_deref())
        {
            for (index, (tool, serialized_tool)) in
                tools.iter().zip(serialized_tools.iter()).enumerate()
            {
                ensure_measurement_not_cancelled(cancellation)?;
                let serialized_tool_bytes = serialized_tool.get().as_bytes();
                context
                    .record_serialized(PromptContextCategory::ToolSchemas, serialized_tool_bytes);
                tool_schema_breakdown.extend(measure_tool_schemas_from_encoded(
                    tool,
                    index,
                    serialized_tool,
                    cancellation,
                )?);
            }
            context.record_sequence_envelope(
                PromptContextCategory::ToolSchemas,
                tools.len(),
                b"tool_schema_array_envelope",
            );
        }
        let text = field_bytes(fields, "text");
        if request.text.is_some() {
            context.record_serialized(
                PromptContextCategory::OtherInjected,
                text.ok_or_else(|| missing_field("text"))?,
            );
        }
        let full_prompt_estimated_tokens = independent_encoded_prompt_estimate(
            [
                instructions.unwrap_or(b"\"\""),
                input_bytes,
                tools_bytes.unwrap_or(b"null"),
                text.unwrap_or(b"null"),
            ],
            cancellation,
        )?;
        let input_item_digests = input
            .iter()
            .map(|item| serialized_digest(item.get().as_bytes(), cancellation))
            .collect::<serde_json::Result<Vec<_>>>()?;
        Self::from_context(
            logical_request_bytes,
            full_prompt_estimated_tokens,
            context,
            tool_schema_breakdown,
            input_item_digests,
        )
    }

    fn from_context(
        logical_request_bytes: u64,
        full_prompt_estimated_tokens: u64,
        context: PromptContextBreakdown,
        tool_schema_breakdown: Vec<ModelToolSchemaTelemetry>,
        input_item_digests: Vec<[u8; 32]>,
    ) -> serde_json::Result<Self> {
        let tool_token_count = i64::try_from(
            context
                .estimated_tokens(PromptContextCategory::ToolSchemas)
                .saturating_add(
                    context.estimated_tokens(PromptContextCategory::DiscoveredToolSchemas),
                ),
        )
        .unwrap_or(i64::MAX);
        let base_instructions_bytes = context.bytes(PromptContextCategory::BaseSystem);
        let tool_schemas_bytes = context
            .bytes(PromptContextCategory::ToolSchemas)
            .saturating_add(context.bytes(PromptContextCategory::DiscoveredToolSchemas));
        let conversation_history_bytes = context
            .bytes(PromptContextCategory::History)
            .saturating_add(context.bytes(PromptContextCategory::ToolOutputs));
        let current_input_bytes = context.bytes(PromptContextCategory::TaskInput);
        let repository_context_bytes = context.bytes(PromptContextCategory::Repository);
        let skills_bytes = context
            .bytes(PromptContextCategory::Skills)
            .saturating_add(context.bytes(PromptContextCategory::SkillCatalog));
        let other_injected_context_bytes = [
            PromptContextCategory::AgentRole,
            PromptContextCategory::Plugins,
            PromptContextCategory::PluginCatalog,
            PromptContextCategory::AppDesktop,
            PromptContextCategory::Collaboration,
            PromptContextCategory::EnvironmentPermissions,
            PromptContextCategory::OtherInjected,
        ]
        .into_iter()
        .fold(0_u64, |total, category| {
            total.saturating_add(context.bytes(category))
        });
        let classified_and_other = context.total_bytes();
        let envelope_overhead_bytes = logical_request_bytes.saturating_sub(classified_and_other);
        let reconciliation_residual_bytes = i128::from(logical_request_bytes)
            .saturating_sub(i128::from(classified_and_other))
            .saturating_sub(i128::from(envelope_overhead_bytes))
            .clamp(i128::from(i64::MIN), i128::from(i64::MAX))
            as i64;
        debug_assert!(
            reconciliation_residual_bytes.abs() <= MODEL_ATTEMPT_RECONCILIATION_TOLERANCE_BYTES
        );

        Ok(Self {
            tool_token_count,
            wire_request_bytes: logical_request_bytes,
            logical_request_bytes,
            base_instructions_bytes,
            tool_schemas_bytes,
            conversation_history_bytes,
            current_input_bytes,
            repository_context_bytes,
            skills_bytes,
            other_injected_context_bytes,
            envelope_overhead_bytes,
            reconciliation_residual_bytes,
            prompt_context_categories: context.measurements(),
            tool_schema_breakdown,
            full_prompt_estimated_tokens,
            reusable_prompt_estimated_tokens: None,
            fixed_prefix_reuse_eligible: false,
            prompt_context_baseline_compared: false,
            stable_context_manifest: StableContextManifest::default(),
            logical_context_tokens: 0,
            active_component_bytes: 0,
            local_constructed_bytes: 0,
            local_reused_bytes: 0,
            local_component_reuse_count: 0,
            baseline_generation: None,
            provider_baseline: ModelAttemptProviderBaseline::StatelessFull,
            previous_response_id_present: false,
            local_projection_policy_active: false,
            input_item_digests,
            fixed_prefix_item_count: context.fixed_prefix_item_count,
            tool_result_attribution: context.tool_result_attribution,
            request_setting_digests: None,
            changed_request_settings: Vec::new(),
            fixed_prefix_change_reasons: Vec::new(),
            history_divergence: None,
            selected_representation: None,
        })
    }

    fn compare_and_remember_prompt_context(
        &mut self,
        baseline: &mut Option<PromptContextBaseline>,
        prompt_cache_key: Option<&str>,
    ) {
        self.prompt_context_baseline_compared = baseline.is_some();
        let comparable_settings = baseline
            .as_ref()
            .and_then(|previous| previous.request_setting_digests.as_ref())
            .zip(self.request_setting_digests.as_ref());
        // A first request has no predecessor to diverge from, so it reports no
        // divergence rather than a vacuous zero.
        self.history_divergence = baseline.as_ref().map(|previous| {
            prefix_divergence(&previous.input_item_digests, &self.input_item_digests)
        });
        if let Some(previous) = baseline.as_ref() {
            for measurement in &mut self.prompt_context_categories {
                // Prepared digests precede fallback and provider formatting;
                // only the measured dispatched representation proves equality.
                measurement.unchanged_from_previous_request = previous
                        .category_hashes
                        .get(measurement.category)
                        .is_some_and(|hash| *hash == measurement.hash);
            }
        }
        let category_hashes = self
            .prompt_context_categories
            .iter()
            .map(|measurement| (measurement.category, measurement.hash))
            .collect::<BTreeMap<_, _>>();
        // Instructions and tool schemas are request sections ahead of every
        // input item. Fixed input items are compared below by exact per-item
        // digest over the leading fixed run, so whole-request category hashes
        // must not decide reuse: context appended after history (such as a
        // developer notice) would otherwise make an intact prefix look changed.
        let ordered_fixed_hashes = ORDERED_FIXED_PREFIX_SECTIONS
            .map(|category| category_hashes.get(category.as_str()).copied());
        self.changed_request_settings.clear();
        self.fixed_prefix_change_reasons.clear();
        if let Some(previous) = baseline.as_ref() {
            for (index, category) in ORDERED_FIXED_PREFIX_SECTIONS.into_iter().enumerate() {
                if previous.ordered_fixed_hashes[index] != ordered_fixed_hashes[index] {
                    self.fixed_prefix_change_reasons
                        .push(category.as_str().to_string());
                }
            }
            if previous.fixed_prefix_item_count != self.fixed_prefix_item_count
                || previous.input_item_digests.get(..previous.fixed_prefix_item_count)
                    != self.input_item_digests.get(..self.fixed_prefix_item_count)
            {
                self.fixed_prefix_change_reasons
                    .push(FIXED_PREFIX_ITEMS_CATEGORY.to_string());
            }
            let mut routing_changed = previous.prompt_cache_key.as_deref() != prompt_cache_key;
            if let Some((previous, current)) = comparable_settings {
                for (field, (previous, current)) in REQUEST_SETTING_FIELDS
                    .into_iter()
                    .zip(previous.iter().zip(current))
                {
                    if previous != current {
                        if field == "service_tier" {
                            routing_changed = true;
                        } else {
                            self.changed_request_settings.push(field);
                            self.fixed_prefix_change_reasons
                                .push(format!("request.{field}"));
                        }
                    }
                }
            } else {
                self.fixed_prefix_change_reasons
                    .push("request.settings_unknown".to_string());
            }
            if routing_changed {
                // The cache key and service tier are routing inputs, not published values.
                self.fixed_prefix_change_reasons.push("request.routing".to_string());
            }
        }
        self.fixed_prefix_reuse_eligible =
            self.prompt_context_baseline_compared && self.fixed_prefix_change_reasons.is_empty();
        self.reusable_prompt_estimated_tokens = baseline
            .as_ref()
            .filter(|_| {
                self.fixed_prefix_reuse_eligible
                    && self
                        .history_divergence
                        .is_some_and(|prefix| prefix.prefix_items_reused == prefix.items_previous)
            })
            .map(|previous| {
                previous
                    .full_prompt_estimated_tokens
                    .min(self.full_prompt_estimated_tokens)
            });
        *baseline = Some(PromptContextBaseline {
            prompt_cache_key: prompt_cache_key.map(str::to_string),
            request_setting_digests: self.request_setting_digests,
            category_hashes,
            ordered_fixed_hashes,
            input_item_digests: self.input_item_digests.clone(),
            fixed_prefix_item_count: self.fixed_prefix_item_count,
            full_prompt_estimated_tokens: self.full_prompt_estimated_tokens,
        });
    }

    pub(super) fn record_stable_context(
        &mut self,
        manifest: &StableContextManifest,
        baseline_generation: Option<u64>,
        provider_baseline: ModelAttemptProviderBaseline,
        previous_response_id_present: bool,
    ) {
        // The original scaffold cannot attest to any of the fail-open
        // representations. Preserve attempt lineage but leave its stable
        // components and projection-derived measurements unavailable.
        let empty_manifest;
        let manifest = if self
            .selected_representation
            .is_some_and(SelectedInputRepresentation::is_reprojected)
        {
            empty_manifest = StableContextManifest::default();
            &empty_manifest
        } else {
            manifest
        };
        self.stable_context_manifest = manifest.clone();
        self.logical_context_tokens = manifest.projected_tokens();
        self.active_component_bytes = manifest.projected_bytes();
        self.local_constructed_bytes = manifest
            .components()
            .iter()
            .filter(|component| component.active && !component.local_reused)
            .map(|component| component.identity.serialized_bytes)
            .fold(0_u64, u64::saturating_add);
        self.local_reused_bytes = manifest
            .components()
            .iter()
            .filter(|component| component.active && component.local_reused)
            .map(|component| component.identity.serialized_bytes)
            .fold(0_u64, u64::saturating_add);
        self.local_component_reuse_count = u64::try_from(
            manifest
                .components()
                .iter()
                .filter(|component| component.active && component.local_reused)
                .count(),
        )
        .unwrap_or(u64::MAX);
        self.baseline_generation = baseline_generation;
        self.provider_baseline = provider_baseline;
        self.previous_response_id_present = previous_response_id_present;
        self.local_projection_policy_active =
            manifest.projection_enabled() && !manifest.fail_open();
    }

    pub(super) fn expected_reusable_input_tokens(&self, input_tokens: Option<i64>) -> Option<i64> {
        let reusable = self.reusable_prompt_estimated_tokens?;
        let input = u64::try_from(input_tokens?).ok()?;
        i64::try_from(
            input
                .saturating_mul(reusable)
                .checked_div(self.full_prompt_estimated_tokens)?,
        )
        .ok()
    }

    pub(super) fn matched_task_reuse_eligible(&self) -> bool {
        self.fixed_prefix_reuse_eligible
            && self.prompt_context_categories.iter().any(|measurement| {
                measurement.category == PromptContextCategory::TaskInput.as_str()
                    && measurement.unchanged_from_previous_request
            })
    }
}

pub(super) fn cache_coverage_below_matched_task_baseline(
    matched_task_reuse_eligible: bool,
    outcome: ModelAttemptOutcome,
    input_tokens: Option<i64>,
    cached_input_tokens: Option<i64>,
) -> Option<u64> {
    if !matched_task_reuse_eligible || outcome != ModelAttemptOutcome::Success {
        return None;
    }
    let input_tokens = u64::try_from(input_tokens?).ok()?;
    let cached_input_tokens = u64::try_from(cached_input_tokens?).ok()?;
    if input_tokens == 0 {
        return None;
    }
    let coverage_bps = cached_input_tokens
        .min(input_tokens)
        .saturating_mul(10_000)
        .checked_div(input_tokens)?;
    (coverage_bps < MATCHED_TASK_CACHE_COVERAGE_BASELINE_BPS).then_some(coverage_bps)
}

fn measure_input_tool_schemas(
    items: &codex_api::ResponsesInput,
    serialized_items: Option<&[&RawValue]>,
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<Vec<ModelToolSchemaTelemetry>> {
    #[derive(Deserialize)]
    struct EncodedSchemas<'a> {
        #[serde(borrow)]
        tools: Vec<&'a RawValue>,
    }

    let mut measured = Vec::new();
    for (item_index, item) in items.iter().enumerate() {
        ensure_measurement_not_cancelled(cancellation)?;
        let tools = match item {
            ResponseItem::AdditionalTools { tools, .. } => tools.as_ref(),
            ResponseItem::ToolSearchOutput { tools, .. } => tools.as_slice(),
            _ => continue,
        };
        let encoded = serialized_items
            .and_then(|items| items.get(item_index))
            .map(|item| serde_json::from_str::<EncodedSchemas<'_>>(item.get()))
            .transpose()?;
        if encoded
            .as_ref()
            .is_some_and(|encoded| encoded.tools.len() != tools.len())
        {
            return Err(serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "encoded input schemas do not match logical schemas",
            )));
        }
        for (index, tool) in tools.iter().enumerate() {
            ensure_measurement_not_cancelled(cancellation)?;
            if codex_tools::LoadableToolSpec::callable_names_from_value(tool).is_none() {
                continue;
            }
            if let Some(encoded) = &encoded {
                measured.extend(measure_tool_schemas_from_encoded(
                    tool,
                    index,
                    encoded.tools[index],
                    cancellation,
                )?);
            } else {
                measured.extend(measure_tool_schemas(
                    tool,
                    index,
                    &serialize_cancellable(tool, cancellation)?,
                    cancellation,
                )?);
            }
        }
    }
    Ok(measured)
}

fn measure_tool_schemas(
    tool: &serde_json::Value,
    index: usize,
    serialized_tool: &[u8],
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<Vec<ModelToolSchemaTelemetry>> {
    let namespace = (tool.get("type").and_then(serde_json::Value::as_str) == Some("namespace"))
        .then(|| tool.get("name").and_then(serde_json::Value::as_str))
        .flatten();
    if let Some(namespace) = namespace
        && let Some(tools) = tool.get("tools").and_then(serde_json::Value::as_array)
    {
        return tools
            .iter()
            .enumerate()
            .map(|(nested_index, nested)| {
                ensure_measurement_not_cancelled(cancellation)?;
                let serialized = serialize_cancellable(nested, cancellation)?;
                Ok(measure_leaf_tool_schema_from_encoded(
                    nested,
                    nested_index,
                    Some(namespace),
                    &serialized,
                ))
            })
            .collect();
    }
    Ok(vec![measure_leaf_tool_schema_from_encoded(
        tool,
        index,
        None,
        serialized_tool,
    )])
}

fn measure_tool_schemas_from_encoded(
    tool: &serde_json::Value,
    index: usize,
    serialized_tool: &RawValue,
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<Vec<ModelToolSchemaTelemetry>> {
    let namespace = (tool.get("type").and_then(serde_json::Value::as_str) == Some("namespace"))
        .then(|| tool.get("name").and_then(serde_json::Value::as_str))
        .flatten();
    if let Some(namespace) = namespace
        && let Some(tools) = tool.get("tools").and_then(serde_json::Value::as_array)
    {
        #[derive(Deserialize)]
        struct EncodedNamespace<'a> {
            #[serde(borrow)]
            tools: Vec<&'a RawValue>,
        }

        let encoded_namespace: EncodedNamespace<'_> = serde_json::from_str(serialized_tool.get())?;
        if tools.len() != encoded_namespace.tools.len() {
            return Err(serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "encoded namespace tools do not match logical tools",
            )));
        }
        return tools
            .iter()
            .zip(encoded_namespace.tools)
            .enumerate()
            .map(|(nested_index, (nested, serialized_nested))| {
                ensure_measurement_not_cancelled(cancellation)?;
                Ok(measure_leaf_tool_schema_from_encoded(
                    nested,
                    nested_index,
                    Some(namespace),
                    serialized_nested.get().as_bytes(),
                ))
            })
            .collect();
    }
    Ok(vec![measure_leaf_tool_schema_from_encoded(
        tool,
        index,
        None,
        serialized_tool.get().as_bytes(),
    )])
}

fn measure_leaf_tool_schema_from_encoded(
    tool: &serde_json::Value,
    index: usize,
    namespace: Option<&str>,
    serialized: &[u8],
) -> ModelToolSchemaTelemetry {
    let name = tool
        .get("name")
        .and_then(serde_json::Value::as_str)
        .or_else(|| tool.get("type").and_then(serde_json::Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| format!("tool_{index}"));
    ModelToolSchemaTelemetry {
        name,
        namespace: namespace.map(str::to_string),
        serialized_bytes: u64::try_from(serialized.len()).unwrap_or(u64::MAX),
        approx_tokens: approx_tokens_from_byte_count(serialized.len()),
        selected_by_model: false,
    }
}

pub(super) fn selected_tool_schema_breakdown(
    schemas: &[ModelToolSchemaTelemetry],
    output_items: &[ResponseItem],
) -> Vec<ModelToolSchemaTelemetry> {
    let selected = output_items
        .iter()
        .filter_map(|item| match item {
            ResponseItem::FunctionCall {
                name, namespace, ..
            }
            | ResponseItem::CustomToolCall {
                name, namespace, ..
            } => Some((namespace.clone(), name.clone())),
            ResponseItem::LocalShellCall { .. } => Some((None, "local_shell".to_string())),
            ResponseItem::ToolSearchCall { .. } => Some((None, "tool_search".to_string())),
            ResponseItem::WebSearchCall { .. } => Some((None, "web_search".to_string())),
            ResponseItem::ImageGenerationCall { .. } => {
                Some((None, "image_generation".to_string()))
            }
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    schemas
        .iter()
        .cloned()
        .map(|mut schema| {
            schema.selected_by_model = selected
                .contains(&(schema.namespace.clone(), schema.name.clone()))
                || (schema.namespace.is_none()
                    && selected.iter().any(|(namespace, name)| {
                        namespace.is_none()
                            && ((name == "web_search" && schema.name.starts_with("web_search"))
                                || (name == "image_generation"
                                    && schema.name.starts_with("image_generation")))
                    }));
            schema
        })
        .collect()
}

fn signed_difference(lhs: u64, rhs: u64) -> i64 {
    i128::from(lhs)
        .saturating_sub(i128::from(rhs))
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn ensure_measurement_not_cancelled(
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<()> {
    if cancellation.is_some_and(CancellationToken::is_cancelled) {
        return Err(serde_json::Error::io(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "request diagnostics cancelled",
        )));
    }
    Ok(())
}

const MEASUREMENT_CHUNK_BYTES: usize = 64 * 1024;

struct CancellableWriter<'a, W> {
    inner: W,
    cancellation: Option<&'a CancellationToken>,
}

impl<'a, W> CancellableWriter<'a, W> {
    fn new(inner: W, cancellation: Option<&'a CancellationToken>) -> Self {
        Self { inner, cancellation }
    }
}

impl<W: Write> Write for CancellableWriter<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.write_all(bytes)?;
        Ok(bytes.len())
    }

    // std's default write_all retries Interrupted; a cancelled diagnostic must
    // propagate it immediately instead of retrying the same write indefinitely.
    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        for chunk in bytes.chunks(MEASUREMENT_CHUNK_BYTES) {
            if self.cancellation.is_some_and(CancellationToken::is_cancelled) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "request diagnostics cancelled",
                ));
            }
            self.inner.write_all(chunk)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn serialize_cancellable(
    value: &impl serde::Serialize,
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<Vec<u8>> {
    ensure_measurement_not_cancelled(cancellation)?;
    let mut writer = CancellableWriter::new(Vec::new(), cancellation);
    serde_json::to_writer(&mut writer, value)?;
    Ok(writer.inner)
}

fn serialized_len_cancellable(
    value: &impl serde::Serialize,
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<u64> {
    #[derive(Default)]
    struct CountingWriter(u64);

    impl Write for CountingWriter {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(u64::try_from(buffer.len()).unwrap_or(u64::MAX));
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    ensure_measurement_not_cancelled(cancellation)?;
    let mut writer = CancellableWriter::new(CountingWriter::default(), cancellation);
    serde_json::to_writer(&mut writer, value)?;
    Ok(writer.inner.0)
}

#[derive(Debug)]
pub(super) struct PostDispatchRequestMeasurements {
    pub(super) measurements: ModelRequestMeasurements,
    pub(super) stable_context_manifest: StableContextManifest,
}

/// Which of the four prepared input representations a request dispatched.
///
/// The other three are prepared and discarded, so only this one's aggregate
/// budget drops may be attributed to the request.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct SelectedInputRepresentation {
    pub(super) stable_context_fallback: bool,
    pub(super) tool_history_fallback: bool,
}

impl SelectedInputRepresentation {
    pub(super) fn source_input(self, prompt: &Prompt) -> Arc<[ResponseItem]> {
        Arc::clone(match (self.stable_context_fallback, self.tool_history_fallback) {
            (false, false) => &prompt.input,
            (true, false) => &prompt.stable_context_fallback_input,
            (false, true) => &prompt.tool_history_fallback_input,
            (true, true) => &prompt.stable_context_tool_history_fallback_input,
        })
    }

    pub(super) fn as_str(self) -> &'static str {
        match (self.stable_context_fallback, self.tool_history_fallback) {
            (false, false) => "projected",
            (true, false) => "stable_context_fallback",
            (false, true) => "tool_history_fallback",
            (true, true) => "stable_context_tool_history_fallback",
        }
    }

    /// A fallback build replaced the logical input, so provenance has to be
    /// recomputed from the items that were actually sent.
    fn is_reprojected(self) -> bool {
        self.stable_context_fallback || self.tool_history_fallback
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn measure_responses_request_after_dispatch(
    request: ResponsesApiRequest,
    prompt: Prompt,
    selected_representation: SelectedInputRepresentation,
    cancellation: CancellationToken,
    logical_request_bytes: Option<u64>,
    encoded_request: Option<Bytes>,
    payload_timing: Option<(Arc<TurnTimingState>, ResponseAttemptIdentity)>,
    diagnostic_permit: Arc<tokio::sync::OwnedSemaphorePermit>,
) -> tokio::task::JoinHandle<PostDispatchRequestMeasurements> {
    let input_reprojected = selected_representation.is_reprojected();
    tokio::spawn(async move {
        let fallback_stable_context_manifest = if input_reprojected {
            StableContextManifest::default()
        } else {
            prompt.stable_context_manifest.clone()
        };
        let blocking_cancellation = cancellation.clone();
        let span = tracing::Span::current();
        let result = tokio::task::spawn_blocking(move || {
            let _permit = diagnostic_permit;
            let _span = span.enter();
            let encoded = encoded_request.as_deref().filter(|_| !blocking_cancellation.is_cancelled());
            let owned_fields = encoded
                .filter(|bytes| bytes.len() >= CANCELLABLE_PARSE_BYTES)
                .and_then(|bytes| {
                    parse_large_json::<BTreeMap<String, Box<RawValue>>>(bytes, &blocking_cancellation).ok()
                });
            let encoded_fields: Option<EncodedRequestFields<'_>> = match (encoded, &owned_fields) {
                (_, Some(fields)) => Some(fields.iter().map(|(key, value)|
                    (key.as_str(), value.as_ref())).collect()),
                (Some(bytes), None) if bytes.len() < CANCELLABLE_PARSE_BYTES =>
                    serde_json::from_slice(bytes).ok(),
                _ => None,
            };
            let parsed_input = encoded_fields.as_ref()
                .and_then(|fields| fields.get("input"))
                .and_then(|raw| MeasurementArray::parse(
                    raw.get().as_bytes(), Some(&blocking_cancellation),
                ).ok());
            let input_items = parsed_input.as_ref().map(MeasurementArray::items);
            if !blocking_cancellation.is_cancelled()
                && let Some((timing, identity)) = payload_timing.as_ref()
                && let Some(fields) = encoded_fields.as_ref()
            {
                timing.record_model_request_sections(
                    &identity.sampling_request_id,
                    &identity.physical_attempt_id,
                    fields,
                    input_items.as_deref(),
                    &|| blocking_cancellation.is_cancelled(),
                );
            }
            // A previous response ID denotes a WS suffix, not the full logical
            // input. Its envelope settings are still useful and need no reparse.
            let full_encoded_fields = encoded_fields.as_ref().filter(|fields| {
                fields.get("previous_response_id").is_none_or(|value| value.get() == "null")
            });
            let mut measured_full_encoded_input = false;
            let measurements = (|| {
                ensure_measurement_not_cancelled(Some(&blocking_cancellation))?;
                let provenance = if input_reprojected {
                    prompt
                        .prompt_provenance
                        .for_reprojected_items(&prompt.input, &request.input.iter().collect::<Vec<_>>())
                } else if let Some(positions) = request.input.logical_positions() {
                    // The Responses Lite envelope can carry hoisted history items.
                    prompt
                        .prompt_provenance
                        .for_sent_order(&request.input.iter().collect::<Vec<_>>(), &positions)
                } else {
                    prompt.prompt_provenance.clone()
                };
                let wire_request_bytes = encoded_request.as_ref().map_or(0, |encoded| {
                    u64::try_from(encoded.len()).unwrap_or(u64::MAX)
                });
                let mut measurements = match (full_encoded_fields, input_items.as_deref()) {
                    (Some(fields), Some(items)) => {
                        ModelRequestMeasurements::for_responses_request_from_encoded_cancellable(
                            &request,
                            &provenance,
                            &prompt.base_instructions,
                            Some(&blocking_cancellation),
                            fields,
                            items,
                            logical_request_bytes.unwrap_or(wire_request_bytes),
                        )
                        .inspect(|_| {
                            measured_full_encoded_input = true;
                        })
                        .or_else(|err| {
                            // An interruption is not an encoded input mismatch.
                            if err.io_error_kind() == Some(std::io::ErrorKind::Interrupted) {
                                return Err(err);
                            }
                            ModelRequestMeasurements::for_responses_request_cancellable(
                                &request,
                                &provenance,
                                &prompt.base_instructions,
                                Some(&blocking_cancellation),
                                logical_request_bytes,
                            )
                        })?
                    }
                    _ => ModelRequestMeasurements::for_responses_request_cancellable(
                        &request,
                        &provenance,
                        &prompt.base_instructions,
                        Some(&blocking_cancellation),
                        logical_request_bytes,
                    )?,
                };
                measurements.wire_request_bytes = wire_request_bytes;
                // Incremental transport bodies still carry their settings.
                measurements.request_setting_digests = encoded_fields
                    .as_ref()
                    .map(|fields| request_setting_digests(fields, &blocking_cancellation))
                    .transpose()?;
                ensure_measurement_not_cancelled(Some(&blocking_cancellation))?;
                Ok::<_, serde_json::Error>(measurements)
            })();
            if !blocking_cancellation.is_cancelled()
                && let (Ok(measured), Some((timing, identity))) =
                    (&measurements, payload_timing.as_ref())
            {
                // Persist only the missing request/representation links. Reuse
                // the existing per-inclusion hashes; do not serialize, hash or
                // tokenize the old tool results a second time.
                let outputs = measured.tool_result_attribution.iter().take(1024).map(|output| {
                    serde_json::json!({"call_id_sha256":output.call_id_sha256,
                        "representation_sha256":output.representation_sha256,
                        "serialized_bytes":output.serialized_bytes})
                }).collect();
                timing.record_model_output_exposures(&identity.sampling_request_id,
                    &identity.physical_attempt_id, outputs, measured.tool_result_attribution.len() <= 1024);
            }
            let stable_context_manifest = if input_reprojected {
                StableContextManifest::default()
            } else if measurements.is_ok() && !blocking_cancellation.is_cancelled() {
                // The shared deferred manifest accepts only the original
                // full prompt input. Reuse the borrowed array where exact.
                let serialized_input = full_encoded_fields
                    .filter(|_| {
                        measured_full_encoded_input
                            && request.input.iter().eq(prompt.input.iter())
                    })
                    .and_then(|fields| fields.get("input"));
                match serialized_input {
                    Some(encoded) => prompt.measured_stable_context_manifest_from_serialized_input(
                        encoded.get().as_bytes(),
                    ),
                    None => prompt.measured_stable_context_manifest(),
                }
            } else {
                prompt.stable_context_manifest
            };
            (measurements, stable_context_manifest)
        })
        .await;
        let mut result = match result {
            Ok((Ok(measurements), stable_context_manifest)) => PostDispatchRequestMeasurements {
                measurements,
                stable_context_manifest,
            },
            Ok((Err(err), stable_context_manifest)) => {
                warn!(target: "codex_core::client", error = %err, "model request diagnostics were unavailable after dispatch");
                PostDispatchRequestMeasurements {
                    measurements: ModelRequestMeasurements::default(),
                    stable_context_manifest,
                }
            }
            Err(err) => {
                warn!(target: "codex_core::client", error = %err, "model request diagnostics task failed after dispatch");
                PostDispatchRequestMeasurements {
                    measurements: ModelRequestMeasurements::default(),
                    stable_context_manifest: fallback_stable_context_manifest,
                }
            }
        };
        result.measurements.selected_representation = Some(selected_representation);
        result
    }.in_current_span())
}
