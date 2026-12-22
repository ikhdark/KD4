//! Select consumed observations for pressure retirement and capture the decision evidence.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use codex_protocol::models::ResponseItem;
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
    BeforeCandidateCut,
    SelectionLimit,
    InsufficientReclaimForLastSlot,
    Selected,
    NoSmallerRecoveryPin,
    UntrackedOutput,
}

impl PressureRetirementReason {
    pub fn matches(self, value: &serde_json::Value) -> bool {
        value.is_string() && <Self as serde::Deserialize>::deserialize(value).ok() == Some(self)
    }
}

#[derive(Default)]
struct RetirementCaptureHashes {
    output_text: BTreeMap<usize, String>,
    output_item: BTreeMap<usize, Option<String>>,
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
        self.pressure_retirement_decision_excluding(
            items, keep_generations, target_tokens, capture, None, usize::MAX, false,
        )
    }

    /// Compute diagnostic alternatives against an immutable item sequence.
    /// Hash each inspected body at most once across the alternatives; the
    /// selector, choice and per-alternative wire evidence remain unchanged.
    pub fn capture_pressure_retirement_alternatives(
        &self,
        items: &[ResponseItem],
        kept_generations: impl IntoIterator<Item = usize>,
    ) -> serde_json::Map<String, serde_json::Value> {
        let mut hashes = RetirementCaptureHashes::default();
        kept_generations.into_iter().map(|keep| {
            let (_, _, decision) = self.pressure_retirement_decision_with_hashes(
                items, keep, u64::MAX, true, None, usize::MAX, false, Some(&mut hashes),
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
            if has_non_text_output(item) || reused.contains(id)
                || sha256(output.as_bytes()) != candidate.derived.bounded_model_output_sha256
            {
                return None;
            }
            let rewrite = self.checkpoint_rewrite(candidate, original_pairs[original_index].map(|call| (call, &original[call])))?;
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
            Some((id, rewrite.saved_tokens_estimate))
        }).collect()
    }

    /// Evaluate a bounded later cut with the same eligibility checks.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn pressure_retirement_decision_excluding(
        &self,
        items: &[ResponseItem],
        keep_generations: usize,
        target_tokens: u64,
        capture: bool,
        exclude: Option<&str>,
        max_calls: usize,
        latest_suffix: bool,
    ) -> (Vec<String>, u64, serde_json::Value) {
        self.pressure_retirement_decision_with_hashes(
            items, keep_generations, target_tokens, capture, exclude, max_calls, latest_suffix, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn pressure_retirement_decision_with_hashes(
        &self,
        items: &[ResponseItem],
        keep_generations: usize,
        target_tokens: u64,
        capture: bool,
        exclude: Option<&str>,
        max_calls: usize,
        latest_suffix: bool,
        mut hashes: Option<&mut RetirementCaptureHashes>,
    ) -> (Vec<String>, u64, serde_json::Value) {
        use PressureRetirementReason as Reason;

        let reused = crate::tool_occurrence::reused_call_ids(items);
        let retired = items
            .iter()
            .filter_map(phase_checkpoint_ids)
            .flatten()
            .collect::<BTreeSet<_>>();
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
        let resolutions = FailureResolutionIndex::default();
        let pairs = crate::tool_occurrence::pairs(items);
        let bounded = max_calls != usize::MAX;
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
                    let mut representation_changed = || {
                        let expected = &candidate.derived.bounded_model_output_sha256;
                        match &mut hashes {
                            Some(hashes) => hashes.output_text.entry(index)
                                .or_insert_with(|| sha256(output.as_bytes())).as_str() != expected,
                            None => sha256(output.as_bytes()) != *expected,
                        }
                    };
                    if reused.contains(call_id) { Reason::ReusedCallId }
                    else if retired.contains(call_id) { Reason::AlreadyRetired }
                    else if has_non_text_output(item) { Reason::NonTextOutput }
                    else if candidate.consumed_by_generation.is_none() { Reason::NotConsumed }
                    else if candidate.consumed_by_generation.as_ref().is_some_and(|generation| kept.contains(&generation)) { Reason::ActiveGeneration }
                    else if !candidate.successful && {
                        resolution_call_id = self.failure_resolution(candidate, &resolutions).map(|resolved| resolved.call_id.as_str());
                        resolution_call_id.is_none()
                    } { Reason::UnresolvedFailure }
                    else if representation_changed() { Reason::RepresentationChanged }
                    else if exclude == Some(call_id) { Reason::BeforeCandidateCut }
                    else if let Some(replacement) = self.checkpoint_rewrite(candidate, pairs[index].map(|call| (call, &items[call]))) {
                        let reclaim = replacement.saved_tokens_estimate;
                        rewrite = Some(replacement);
                        // Collect every eligible pair before choosing a suffix.
                        if latest_suffix || selected.len() >= max_calls {
                            Reason::SelectionLimit
                        } else if selected.len() == max_calls - 1 && reclaim < target_tokens - saved {
                            Reason::InsufficientReclaimForLastSlot
                        } else {
                            saved = saved.saturating_add(reclaim);
                            selected.push(call_id.to_owned());
                            Reason::Selected
                        }
                    } else { Reason::NoSmallerRecoveryPin }
                } else { Reason::UntrackedOutput };
            if (capture && (observed < 1024 || reason == Reason::Selected))
                || (bounded && rewrite.is_some())
            {
                rows.push((item, call_id, output.len(), candidate, rewrite, resolution_call_id, reason, index));
            }
            observed += 1;
        }
        // In a suffix trial the first feasible suffix from the right is
        // the latest possible cut under the original batch-size ceiling.
        if latest_suffix && max_calls > 0 && target_tokens > 0 {
            let mut best = BTreeSet::new();
            let mut total = 0u128;
            for (index, row) in rows.iter().enumerate().rev() {
                let Some(rewrite) = &row.4 else { continue };
                let reclaim = u128::from(rewrite.saved_tokens_estimate);
                best.insert((reclaim, index));
                total += reclaim;
                if best.len() > max_calls && let Some((removed, _)) = best.pop_first() {
                    total -= removed;
                }
                if total >= u128::from(target_tokens) {
                    break;
                }
            }
            if total >= u128::from(target_tokens) {
                saved = u64::try_from(total).unwrap_or(u64::MAX);
                let mut indices = best.into_iter().map(|(_, index)| index).collect::<Vec<_>>();
                indices.sort_unstable();
                for index in indices {
                    rows[index].6 = Reason::Selected;
                    selected.push(rows[index].1.to_owned());
                }
            }
        }
        // Keep the original oldest-first choice when it works. If a weak old
        // output made the bounded alternative infeasible, the largest savings
        // under the same limit determine whether any valid cut can meet it.
        if !latest_suffix && bounded && saved < target_tokens && max_calls > 0 {
            let mut ranked = rows.iter().enumerate().filter_map(|(index, row)| {
                row.4.as_ref().map(|rewrite| (std::cmp::Reverse(rewrite.saved_tokens_estimate), index))
            }).collect::<Vec<_>>();
            ranked.sort_unstable();
            let mut alternative_saved = 0u64;
            let mut alternative_rows = BTreeSet::new();
            for (std::cmp::Reverse(reclaim), index) in ranked.into_iter().take(max_calls) {
                alternative_saved = alternative_saved.saturating_add(reclaim);
                alternative_rows.insert(index);
                if alternative_saved >= target_tokens {
                    break;
                }
            }
            if alternative_saved >= target_tokens {
                saved = alternative_saved;
                selected.clear();
                for (index, row) in rows.iter_mut().enumerate() {
                    if alternative_rows.contains(&index) {
                        row.6 = Reason::Selected;
                        selected.push(row.1.to_owned());
                    } else if row.6 == Reason::Selected {
                        row.6 = Reason::SelectionLimit;
                    }
                }
            }
        }
        let decisions = if capture {
            let mut decisions = Vec::new();
            for (item, call_id, output_bytes, candidate, rewrite, resolution_call_id, reason, index) in rows {
                if decisions.len() >= 1024 && reason != Reason::Selected {
                    continue;
                }
                let output_item_sha256 = match &mut hashes {
                    Some(hashes) => hashes.output_item.entry(index)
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
                        "preserved":candidate.checkpoint_preservation(rewrite.pin),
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
