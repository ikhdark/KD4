//! Select consumed observations for pressure retirement and capture the decision evidence.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;

use codex_protocol::models::ResponseItem;
use codex_utils_output_truncation::approx_token_count;
use sha2::Digest;
use sha2::Sha256;

use crate::digest_writer::DigestWriter;
use crate::tool_history::ModelGenerationId;
use crate::tool_history::ToolHistoryState;
use crate::tool_history::canonical_textual_output_identity;
use crate::tool_history::has_non_text_output;
use crate::tool_history::phase_checkpoint_ids;
use crate::tool_history::sha256;

use super::CheckpointRewrite;
use super::FailureResolutionIndex;
use super::MINIMUM_RAW_TOKENS;
use super::MINIMUM_RELATIVE_SAVINGS_PERCENT;
use super::MINIMUM_SAVED_TOKENS;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PressureRetirementReason {
    TargetSatisfied,
    ReusedCallId,
    AlreadyRetired,
    NonTextOutput,
    NotConsumed,
    ActiveGeneration,
    UnresolvedFailure,
    RepresentationChanged,
    ReasoningPrefix,
    BeforeCandidateCut,
    Selected,
    NoSmallerRecoveryPin,
    UntrackedOutput,
}

impl PressureRetirementReason {
    pub fn matches(self, value: &serde_json::Value) -> bool {
        value.is_string() && <Self as serde::Deserialize>::deserialize(value).ok() == Some(self)
    }
}

/// Bound to one immutable history and ledger. Only multi-pass diagnostics
/// retain pricing and evidence, keyed by output position (not call ID).
struct RetirementFacts<'a> {
    items: &'a [ResponseItem],
    protected_end: usize,
    reused: HashSet<&'a str>,
    retired: BTreeSet<String>,
    pairs: Vec<Option<usize>>,
    resolutions: FailureResolutionIndex<'a>,
    shared: Option<RetirementCapture<'a>>,
}

impl<'a> RetirementFacts<'a> {
    fn new(items: &'a [ResponseItem]) -> Self {
        // A new checkpoint also replaces the previous recovery index. If
        // that index can be inside the prefix, even a later cut is unsafe.
        let protected_end = match items.iter().rposition(|item| matches!(item, ResponseItem::Reasoning { .. })) {
            Some(last) if ToolHistoryState::has_phase_checkpoint(&items[..last]) => items.len(),
            Some(last) => last + 1,
            None => 0,
        };
        Self::for_projection(items, protected_end)
    }

    fn for_projection(items: &'a [ResponseItem], protected_end: usize) -> Self {
        Self {
            items,
            protected_end,
            reused: crate::tool_occurrence::reused_call_ids(items),
            retired: items.iter().filter_map(phase_checkpoint_ids).flatten().collect(),
            pairs: crate::tool_occurrence::pairs(items),
            resolutions: FailureResolutionIndex::default(),
            shared: None,
        }
    }
}

#[derive(Default)]
struct RetirementCapture<'a> {
    prices: BTreeMap<usize, Result<CheckpointRewrite<'a>, PressureRetirementReason>>,
    output_item: BTreeMap<usize, Option<String>>,
    preserved: BTreeMap<usize, serde_json::Value>,
}

fn retirement_item_sha256(item: &ResponseItem) -> Option<String> {
    let mut digest = Sha256::new();
    serde_json::to_writer(DigestWriter(&mut digest), item).ok()?;
    Some(hex::encode(digest.finalize()))
}

impl ToolHistoryState {
    /// Context-pressure retirement, run before an LLM compaction: consumed,
    /// successful-or-resolved outputs whose exact text is still inline and
    /// whose exact recovery rewrite saves tokens, oldest first. Outputs first consumed by
    /// the newest `keep_generations` generations stay inline as the active
    /// working set. Stops once `target_tokens` estimated tokens are saved and
    /// returns the selected call IDs with the estimated saving.
    pub fn pressure_retirement_selection(
        &self,
        items: &[ResponseItem],
        keep_generations: usize,
        target_tokens: u64,
    ) -> (Vec<String>, u64) {
        let (calls, saved, _) = self.pressure_retirement_decision(items, keep_generations, target_tokens, false);
        (calls, saved)
    }

    /// Only a private compaction input may reset the prefix. Its pins
    /// never enter live history, even on cancellation or refusal.
    pub fn compaction_retirement_selection(
        &self,
        items: &[ResponseItem],
        keep_generations: usize,
        target_tokens: u64,
    ) -> (Vec<String>, u64) {
        let mut facts = RetirementFacts::for_projection(items, /*protected_end*/ 0);
        let (calls, saved, _) = self.pressure_retirement_decision_with_facts(
            &mut facts, keep_generations, target_tokens, false, false,
        );
        (calls, saved)
    }

    /// Policy and preservation evidence from the same selector, not a second
    /// eligibility implementation. Diagnostic receipts are excluded from the
    /// sampling projection, not assertions that a consumer is finished.
    pub fn pressure_retirement_decision(
        &self,
        items: &[ResponseItem],
        keep_generations: usize,
        target_tokens: u64,
        capture: bool,
    ) -> (Vec<String>, u64, serde_json::Value) {
        self.pressure_retirement_decision_with_facts(
            &mut RetirementFacts::new(items), keep_generations, target_tokens, capture, false,
        )
    }

    /// The latest cut that saves `target_tokens`, with the same eligibility
    /// checks. Selects nothing if no cut can.
    pub fn pressure_retirement_suffix(
        &self,
        items: &[ResponseItem],
        keep_generations: usize,
        target_tokens: u64,
    ) -> (Vec<String>, u64, serde_json::Value) {
        self.pressure_retirement_decision_with_facts(
            &mut RetirementFacts::new(items), keep_generations, target_tokens, true, true,
        )
    }

    /// Compute diagnostic alternatives against an immutable item sequence.
    /// Share exact pair prices and evidence, never a generation cut or selection.
    pub fn capture_pressure_retirement_alternatives(
        &self,
        items: &[ResponseItem],
        kept_generations: impl IntoIterator<Item = usize>,
    ) -> serde_json::Map<String, serde_json::Value> {
        let mut facts = RetirementFacts::new(items);
        facts.shared = Some(RetirementCapture::default());
        kept_generations.into_iter().map(|keep| {
            let (_, _, decision) = self.pressure_retirement_decision_with_facts(
                &mut facts, keep, u64::MAX, true, false,
            );
            (keep.to_string(), decision)
        }).collect()
    }

    /// Charge a rewrite only when the completed logical prompt actually
    /// included the exact output and any call text that would be replaced.
    pub fn pressure_retirement_rent<'a>(
        &self,
        selected_calls: &[String],
        original: &[ResponseItem],
        delivered: &'a [ResponseItem],
    ) -> BTreeMap<&'a str, u64> {
        self.pressure_retirement_rent_with_projection(
            selected_calls, original, delivered, |_, _, _| false,
        )
    }

    /// The request formatter can also attest that a different display is the
    /// exact standalone projection of this call and output, not a reference.
    pub fn pressure_retirement_rent_with_projection<'a>(
        &self,
        selected_calls: &[String],
        original: &[ResponseItem],
        delivered: &'a [ResponseItem],
        standalone: impl Fn(usize, &ResponseItem, &ResponseItem) -> bool,
    ) -> BTreeMap<&'a str, u64> {
        let selected: BTreeSet<&str> = selected_calls.iter().map(String::as_str).collect();
        let original_pairs = crate::tool_occurrence::pairs(original);
        let delivered_pairs = crate::tool_occurrence::pairs(delivered);
        let reused = crate::tool_occurrence::reused_call_ids(delivered);
        let original_positions = original.iter().enumerate().filter_map(|(index, item)| {
            let (_, is_call, id) = crate::tool_occurrence::identity(item)?;
            (!is_call && selected.contains(id)).then_some((id, index))
        }).collect::<BTreeMap<_, _>>();
        delivered.iter().enumerate().filter_map(|(index, item)| {
            let (id, output) = canonical_textual_output_identity(item)?;
            let &original_index = original_positions.get(id)?;
            let candidate = self.candidates.get(id)?;
            if has_non_text_output(item) || reused.contains(id) {
                return None;
            }
            let call = original_pairs[original_index].map(|call| (call, &original[call]));
            let expected = &candidate.derived.bounded_model_output_sha256;
            if sha256(output.as_bytes()) != *expected {
                let source = &original[original_index];
                let (_, raw) = canonical_textual_output_identity(source)?;
                if has_non_text_output(source) || sha256(raw.as_bytes()) != *expected
                    || call.is_none()
                    || !standalone(index, &delivered[delivered_pairs[index]?], source)
                {
                    return None;
                }
            }
            let rewrite = self.checkpoint_rewrite(candidate, call)?;
            if let Some(argument) = rewrite.argument {
                let actual = &delivered[delivered_pairs[index]?];
                let matches = match (&original[argument.index], actual) {
                    (ResponseItem::FunctionCall { arguments, .. }, ResponseItem::FunctionCall { arguments: actual, .. })
                    | (ResponseItem::CustomToolCall { input: arguments, .. }, ResponseItem::CustomToolCall { input: actual, .. }) => arguments == actual,
                    _ => false,
                };
                if !matches {
                    return None;
                }
            }
            // Keep the exact pin and any matched argument-stub saving. Swap
            // only the raw output estimate for the text the provider saw.
            let rent = rewrite.saved_tokens_estimate
                .saturating_add(approx_token_count(&output) as u64)
                .saturating_sub(candidate.derived.bounded_model_output_tokens);
            (rent > 0).then_some((id, rent))
        }).collect()
    }

    fn pressure_retirement_decision_with_facts<'a>(
        &'a self,
        facts: &mut RetirementFacts<'a>,
        keep_generations: usize,
        target_tokens: u64,
        capture: bool,
        latest_suffix: bool,
    ) -> (Vec<String>, u64, serde_json::Value) {
        use PressureRetirementReason as Reason;

        let items = facts.items;
        let mut kept = Vec::<&ModelGenerationId>::with_capacity(keep_generations);
        for (call_id, _) in items
            .iter()
            .rev()
            .filter_map(canonical_textual_output_identity)
        {
            if kept.len() >= keep_generations {
                break;
            }
            if let Some(generation) = self
                .candidates
                .get(call_id)
                .and_then(|candidate| candidate.consumed_by_generation.as_ref())
                && !kept.contains(&generation)
            {
                kept.push(generation);
            }
        }
        let mut selected = Vec::new();
        let mut saved = 0u64;
        let mut observed = 0usize;
        let mut rows = Vec::new();
        for (index, item) in items.iter().enumerate() {
            if saved >= target_tokens && !capture {
                break;
            }
            let Some((call_id, output)) = canonical_textual_output_identity(item) else {
                continue;
            };
            let candidate = self.candidates.get(call_id);
            let mut rewrite = None;
            let mut resolution_call_id = None;
            let reason = if saved >= target_tokens { Reason::TargetSatisfied }
                else if let Some(candidate) = candidate {
                    if facts.reused.contains(call_id) { Reason::ReusedCallId }
                    else if facts.retired.contains(call_id) { Reason::AlreadyRetired }
                    else if has_non_text_output(item) { Reason::NonTextOutput }
                    else if candidate.consumed_by_generation.is_none() { Reason::NotConsumed }
                    else if candidate.consumed_by_generation.as_ref().is_some_and(|generation| kept.contains(&generation)) { Reason::ActiveGeneration }
                    else if !candidate.successful && {
                        resolution_call_id = self.failure_resolution(candidate, &facts.resolutions).map(|resolved| resolved.call_id.as_str());
                        resolution_call_id.is_none()
                    } { Reason::UnresolvedFailure }
                    // A pin can shorten the argument as well as the output.
                    else if index < facts.protected_end
                        || facts.pairs[index].is_some_and(|call| call < facts.protected_end)
                    { Reason::ReasoningPrefix }
                    else {
                        let price = || {
                            if sha256(output.as_bytes()) != candidate.derived.bounded_model_output_sha256 {
                                return Err(Reason::RepresentationChanged);
                            }
                            let call = facts.pairs[index].map(|call| (call, &items[call]));
                            self.checkpoint_rewrite(candidate, call).ok_or(Reason::NoSmallerRecoveryPin)
                        };
                        let priced = match &mut facts.shared {
                            Some(shared) => shared.prices.entry(index).or_insert_with(price).clone(),
                            None => price(),
                        };
                        match priced {
                            Err(reason) => reason,
                            Ok(replacement) => {
                                let reclaim = replacement.saved_tokens_estimate;
                                rewrite = Some(replacement);
                                // Collect every eligible pair before choosing a suffix.
                                if latest_suffix {
                                    Reason::BeforeCandidateCut
                                } else {
                                    saved = saved.saturating_add(reclaim);
                                    selected.push(call_id.to_owned());
                                    Reason::Selected
                                }
                            }
                        }
                    }
                } else { Reason::UntrackedOutput };
            if (capture && (observed < 1024 || reason == Reason::Selected))
                || (latest_suffix && rewrite.is_some())
            {
                rows.push((item, call_id, output.len(), candidate, rewrite, resolution_call_id, reason, index));
            }
            observed += 1;
        }
        if latest_suffix && target_tokens > 0 {
            let mut suffix = Vec::new();
            for (index, row) in rows.iter().enumerate().rev() {
                let Some(rewrite) = &row.4 else { continue };
                suffix.push(index);
                saved = saved.saturating_add(rewrite.saved_tokens_estimate);
                if saved >= target_tokens {
                    break;
                }
            }
            if saved >= target_tokens {
                for index in suffix.into_iter().rev() {
                    rows[index].6 = Reason::Selected;
                    selected.push(rows[index].1.to_owned());
                }
            } else {
                saved = 0;
            }
        }
        let decisions = if capture {
            let mut decisions = Vec::new();
            for (item, call_id, output_bytes, candidate, rewrite, resolution_call_id, reason, index) in rows {
                if decisions.len() >= 1024 && reason != Reason::Selected {
                    continue;
                }
                let output_item_sha256 = match &mut facts.shared {
                    Some(shared) => shared.output_item.entry(index)
                        .or_insert_with(|| retirement_item_sha256(item)).clone(),
                    None => retirement_item_sha256(item),
                };
                decisions.push(serde_json::json!({
                    "call_id":call_id, "reason":reason,
                    "artifact_id":candidate.map(|candidate| &candidate.artifact_id),
                    "output_sha256":candidate.map(|candidate| &candidate.derived.bounded_model_output_sha256),
                    "output_item_sha256":output_item_sha256,
                    "model_bytes":output_bytes,
                    "model_tokens_estimate":candidate.map(|candidate| candidate.derived.bounded_model_output_tokens),
                    "pin_tokens_estimate":rewrite.as_ref().map(|rewrite| rewrite.pin.estimated_tokens),
                    "replacement":rewrite.as_ref().map(CheckpointRewrite::evidence),
                    "eligibility_state":candidate.map(|candidate| serde_json::json!({
                        "complete":candidate.complete,
                        "projection_eligible":candidate.projection_eligible,
                        "successful":candidate.successful,
                        "consumed_by_generation":candidate.consumed_by_generation,
                        "in_kept_generations":candidate.consumed_by_generation.as_ref()
                            .is_some_and(|generation| kept.contains(&generation)),
                        "source_dependencies_current":candidate.source_dependencies_current,
                        "source_dependencies":candidate.source_dependencies,
                    })),
                    "lifecycle":candidate.zip(rewrite.as_ref()).filter(|_| reason == Reason::Selected).map(|(candidate, rewrite)| serde_json::json!({
                        "eligibility_rule":"consumed_exact_text_with_smaller_complete_recovery_pair_v2",
                        "consumed_by_generation":candidate.consumed_by_generation,
                        "successful":candidate.successful,
                        "resolution_call_id":resolution_call_id,
                        "complete":candidate.complete,
                        "projection_eligible":candidate.projection_eligible,
                        "kept_generations":keep_generations,
                        "minimum_raw_tokens":MINIMUM_RAW_TOKENS,
                        "minimum_saved_tokens":MINIMUM_SAVED_TOKENS,
                        "minimum_relative_savings_percent":MINIMUM_RELATIVE_SAVINGS_PERCENT,
                        "artifact_sha256":candidate.artifact_sha256,
                        "artifact_bytes":candidate.artifact_bytes,
                        "preserved":match &mut facts.shared {
                            Some(shared) => shared.preserved.entry(index)
                                .or_insert_with(|| candidate.checkpoint_preservation(rewrite.pin)).clone(),
                            None => candidate.checkpoint_preservation(rewrite.pin),
                        },
                        "semantic_necessity":"unknown; not an eligibility input",
                    })),
                }));
            }
            decisions
        } else {
            Vec::new()
        };
        (selected, saved, serde_json::json!({"schema_version":1,
            "rule":if latest_suffix { "consumed_successful_or_resolved_exact_text_smaller_pair_latest_suffix_v1" }
                else { "consumed_successful_or_resolved_exact_text_smaller_pair_oldest_first_v2" },
            "keep_generations":keep_generations, "kept_generations":kept,
            "target_tokens_estimate":target_tokens,
            "minimum_raw_tokens":MINIMUM_RAW_TOKENS,
            "minimum_saved_tokens":MINIMUM_SAVED_TOKENS,
            "minimum_relative_savings_percent":MINIMUM_RELATIVE_SAVINGS_PERCENT,
            "complete":observed == decisions.len(), "actual_count":observed, "rows":decisions}))
    }
}
