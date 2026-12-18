//! Request diagnostics and attribution; never authorizes provider-held history reuse.

mod encoding;
mod logical_input;
mod post_dispatch;
mod tool_schemas;

pub(super) use logical_input::LogicalInputMeasurementCache;
pub(super) use post_dispatch::{
    PostDispatchRequestMeasurements, SelectedInputRepresentation,
    measure_responses_request_after_dispatch,
};
pub(super) use tool_schemas::{SelectedOutputTools, selected_tool_schema_breakdown};

use std::collections::BTreeMap;

use codex_conversation::context::PromptContextBreakdown;
use codex_conversation::context::PromptContextCategory;
use codex_conversation::context::PromptContextMeasurement;
use codex_conversation::stable_context::StableContextManifest;
use codex_otel::ModelAttemptOutcome;
use codex_otel::ModelAttemptProviderBaseline;
use codex_otel::ModelToolResultTelemetry;
use codex_otel::ModelToolSchemaTelemetry;
use codex_protocol::protocol::TurnTimingRequestTokenCategories;
use codex_protocol::protocol::TurnTimingTokenCategoryBasis;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use encoding::{EncodedRequestFields, serialized_digest};

/// Independent component serialization adds small JSON wrappers that are represented as envelope
/// overhead in the final request. This is a diagnostic bound, not a request-building requirement.
const MODEL_ATTEMPT_RECONCILIATION_TOLERANCE_BYTES: i64 = 256;
pub(super) const MATCHED_TASK_CACHE_COVERAGE_BASELINE_BPS: u64 = 8_500;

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

/// Request settings that shape the provider's rendered prompt or cache
/// routing. Input (including embedded policy and tools) already has category
/// and per-item digests. Transport fields such as `client_metadata` change
/// per request by design and are excluded.
const REQUEST_SETTING_FIELDS: [&str; 6] = [
    "model",
    "reasoning",
    "text",
    "tool_choice",
    "parallel_tool_calls",
    "service_tier",
];

type RequestSettingDigests = [Option<[u8; 32]>; REQUEST_SETTING_FIELDS.len()];

/// Lite input categories checked by whole-category hash in addition to
/// the leading fixed run. Reuse eligibility and the telemetry that explains it
/// share this list so they cannot diverge.
const ORDERED_FIXED_PREFIX_SECTIONS: [PromptContextCategory; 2] = [
    PromptContextCategory::BaseSystem,
    PromptContextCategory::ToolSchemas,
];

/// Reported when the leading fixed input items changed. The individual
/// categories inside that run are not separable by whole-request hash, so the
/// run is named as one cause rather than guessing a category.
const FIXED_PREFIX_ITEMS_CATEGORY: &str = "fixed_prefix_items";

/// Digests each request setting exactly as dispatched; an omitted setting has
/// no digest, unlike a setting explicitly serialized as null.
fn request_setting_digests(
    fields: &EncodedRequestFields<'_>,
    cancellation: &CancellationToken,
) -> serde_json::Result<RequestSettingDigests> {
    let mut digests = [None; REQUEST_SETTING_FIELDS.len()];
    for (digest, field) in digests.iter_mut().zip(REQUEST_SETTING_FIELDS) {
        if let Some(value) = fields.get(field) {
            *digest = Some(serialized_digest(value, Some(cancellation))?);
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
        }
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
        // The Lite policy and tool catalog are attributed from input. Compare
        // their category hashes and check the leading fixed run below by exact
        // per-item digest, without blaming other categories for context appended
        // after history (such as a developer notice).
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

fn signed_difference(lhs: u64, rhs: u64) -> i64 {
    i128::from(lhs)
        .saturating_sub(i128::from(rhs))
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}
