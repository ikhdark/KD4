use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;

use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ResponseItem;
use tracing::info;
use tracing::trace;

use crate::client_common::Prompt;
use crate::session::context_window;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::registry::ProviderReadOffer;
use crate::turn_timing::TurnTimingState;

use super::AdmissionRefusedProjection;
use super::context_maintenance::ProjectedPromptPressure;
use super::context_maintenance::can_defer_compaction_once;

/// Token estimates for the largest transport representation of a prepared prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PromptTokenEstimates {
    /// The content-based local estimate, with no provider calibration.
    pub(crate) local_tokens: i64,
    /// The local estimate with an observed prompt prefix calibrated to its
    /// provider measurement; content past that prefix keeps its local cost.
    pub(crate) calibrated_tokens: i64,
}

/// Estimates immutable prepared inputs, including their eligible full-reseed representations.
/// No session lock is held while projecting or estimating admission candidates.
pub(crate) async fn prompt_token_estimates(
    sess: &Session,
    turn: &TurnContext,
    prompt: &Prompt,
) -> PromptTokenEstimates {
    let inputs = prompt.get_formatted_admission_views();
    let bases = inputs
        .into_iter()
        .map(|input| prompt.calibration_basis_for_provider_view(input, 0))
        .collect::<Vec<_>>();
    let local_tokens = bases
        .iter()
        .map(|basis| basis.local_tokens)
        .max()
        .unwrap_or(0);
    let calibrated_tokens = {
        let state = sess.state.lock().await;
        bases
            .iter()
            .map(|basis| {
                state.prompt_token_calibration.estimate_prompt(
                    &turn.model_info.slug,
                    basis,
                )
            })
            .max()
            .unwrap_or(0)
    };
    PromptTokenEstimates {
        local_tokens,
        calibrated_tokens,
    }
}

const MAX_STAGED_READ_OFFERS: usize = 64;
const MAX_PROMPT_OFFER_TRIALS: usize = 8;

#[derive(Default)]
pub(crate) struct ProviderReadOffers(Mutex<Vec<(Arc<ProviderReadOffer>, bool)>>);

impl ProviderReadOffers {
    pub(crate) fn stage(&self, offer: ProviderReadOffer) -> bool {
        let mut entries = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if entries.len() >= MAX_STAGED_READ_OFFERS {
            return false;
        }
        entries.push((Arc::new(offer), false));
        true
    }

    pub(super) fn has_entries(&self) -> bool {
        !self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_empty()
    }

    pub(super) fn applies_to(&self, canonical_history: &[ResponseItem]) -> bool {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().any(|(entry, _)| {
            unique_read_output(canonical_history, &entry.call_id)
                .is_some_and(|(_, text)| text == entry.full)
        })
    }

    fn snapshot(&self) -> Vec<(Arc<ProviderReadOffer>, bool)> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// Attribute inline bytes from the selected formatted logical request, not
    /// from its canonical source or the physical WebSocket replay suffix.
    /// An offer must not mark the original output consumed. A request-local
    /// alias is lossless and preserves the canonical consumption contract.
    pub(super) fn observe_completion<'a>(
        &self,
        input: &'a [ResponseItem],
        formatted_input: Option<&[ResponseItem]>,
        timing: &TurnTimingState,
    ) -> std::borrow::Cow<'a, [ResponseItem]> {
        let mut entries = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut offered_indices = HashSet::new();
        entries.retain_mut(|(entry, pinned)| {
            let Some((index, text)) = unique_read_output(input, &entry.call_id) else {
                return true;
            };
            if text == entry.offer {
                offered_indices.insert(index);
                if !*pinned {
                    record_provider_read(timing, entry, Some(&[]), "provider_recovery_offer_no_inline_ranges");
                    *pinned = true;
                }
                return true;
            }
            if text == entry.full {
                // The first accepted offer has its own zero-inline receipt.
                // Observing the canonical result later does not replace it.
                if !*pinned {
                    match formatted_input.and_then(|input| unique_read_output(input, &entry.call_id)) {
                        Some((_, formatted)) if formatted == entry.full => record_provider_read(
                            timing, entry, None, "exact_immutable_delivered_snapshot_ranges",
                        ),
                        Some((_, formatted)) => {
                            let ranges = formatted_read_inline_ranges(&entry.full, formatted);
                            record_provider_read(
                                timing, entry, Some(&ranges), "selected_provider_read_literal_ranges",
                            );
                        }
                        None => record_provider_read(
                            timing, entry, Some(&[]), "selected_provider_read_representation_unavailable",
                        ),
                    }
                }
                return false;
            }
            true
        });
        if offered_indices.is_empty() {
            std::borrow::Cow::Borrowed(input)
        } else {
            std::borrow::Cow::Owned(input.iter().enumerate()
                .filter(|(index, _)| !offered_indices.contains(index))
                .map(|(_, item)| item.clone())
                .collect())
        }
    }
}

pub(super) struct FinishReadOfferMeasurements {
    pub(super) offers: Arc<ProviderReadOffers>,
    pub(super) timing: Arc<TurnTimingState>,
}

impl Drop for FinishReadOfferMeasurements {
    fn drop(&mut self) {
        let mut entries = self.offers.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for (entry, pinned) in entries.drain(..) {
            if !pinned {
                record_provider_read(&self.timing, &entry, Some(&[]), "no_completed_provider_delivery_observed");
            }
        }
    }
}

fn record_provider_read(
    timing: &TurnTimingState,
    entry: &ProviderReadOffer,
    inline_ranges: Option<&[(u64, u64)]>,
    basis: &str,
) {
    let mut receipt = entry.receipt.clone();
    if let Some(ranges) = inline_ranges {
        receipt["ranges"] = serde_json::json!(ranges);
        receipt["basis"] = serde_json::json!(basis);
    }
    timing.record_native_operation(
        &entry.execution_id, &entry.call_id, "read", Some(receipt), entry.history.clone(),
    );
}

/// Formatter sharing preserves row order. It either keeps the literal row
/// text, replaces it with range-tagged parts (literal or alias), or emits a
/// whole-result alias without rows. Count only verified literal bytes.
fn formatted_read_inline_ranges(full: &str, formatted: &str) -> Vec<(u64, u64)> {
    use serde_json::Value;

    let (Ok(full), Ok(formatted)) = (
        serde_json::from_str::<Value>(full),
        serde_json::from_str::<Value>(formatted),
    ) else {
        return Vec::new();
    };
    let (Some(full), Some(formatted)) = (full["results"].as_array(), formatted["results"].as_array())
    else {
        return Vec::new();
    };
    if full.len() != formatted.len() {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    for (source, projected) in full.iter().zip(formatted) {
        let (Some(source_start), Some(source_end), Some(source_text)) = (
            source["canonical_range"]["start"].as_u64(),
            source["canonical_range"]["end"].as_u64(),
            source["text"].as_str(),
        ) else {
            continue;
        };
        if source_end.checked_sub(source_start) != Some(source_text.len() as u64)
            || projected["canonical_range"] != source["canonical_range"]
        {
            continue;
        }
        let mut count_literal = |item: &Value| {
            let (Some(start), Some(end), Some(text)) = (
                item["canonical_range"]["start"].as_u64(),
                item["canonical_range"]["end"].as_u64(),
                item["text"].as_str(),
            ) else {
                return;
            };
            if source_start <= start && start < end && end <= source_end
                && source_text.get((start - source_start) as usize..(end - source_start) as usize)
                    == Some(text)
            {
                ranges.push((start, end));
            }
        };
        if let Some(parts) = projected["included_content"].as_array() {
            parts.iter().for_each(count_literal);
        } else {
            count_literal(projected);
        }
    }
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut() && start <= last.1 {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

fn unique_read_output<'a>(input: &'a [ResponseItem], id: &str) -> Option<(usize, &'a str)> {
    use codex_protocol::models::FunctionCallOutputBody;
    let mut found = None;
    for (index, item) in input.iter().enumerate() {
        if let ResponseItem::FunctionCallOutput { call_id, output, .. } = item
            && call_id == id
        {
            if found.is_some() {
                return None;
            }
            let FunctionCallOutputBody::Text(text) = &output.body else {
                return None;
            };
            found = Some((index, text.as_str()));
        }
    }
    found
}

pub(super) type ReadOutputIndex<'a> =
    std::collections::HashMap<&'a str, Option<(usize, &'a str)>>;

fn provider_inputs(prompt: &Prompt) -> [&Arc<[ResponseItem]>; 4] {
    [
        &prompt.input, &prompt.stable_context_fallback_input,
        &prompt.tool_history_fallback_input, &prompt.stable_context_tool_history_fallback_input,
    ]
}

pub(super) fn provider_read_indexes(prompt: &Prompt) -> [Arc<ReadOutputIndex<'_>>; 4] {
    use codex_protocol::models::FunctionCallOutputBody;
    let inputs = provider_inputs(prompt);
    let mut indexes: [Arc<ReadOutputIndex<'_>>; 4] = std::array::from_fn(|_| Arc::default());
    for (i, input) in inputs.iter().enumerate() {
        if let Some(j) = inputs[..i].iter().position(|prior| Arc::ptr_eq(prior, input)) {
            indexes[i] = Arc::clone(&indexes[j]);
            continue;
        }
        let mut index_map = ReadOutputIndex::new();
        for (index, item) in input.iter().enumerate() {
            if let ResponseItem::FunctionCallOutput { call_id, output, .. } = item {
                let position = match &output.body {
                    FunctionCallOutputBody::Text(text) => Some((index, text.as_str())),
                    _ => None,
                };
                index_map.entry(call_id.as_str()).and_modify(|entry| *entry = None).or_insert(position);
            }
        }
        indexes[i] = Arc::new(index_map);
    }
    indexes
}

pub(super) fn project_provider_read_outputs(
    prompt: &Prompt,
    indexes: &[Arc<ReadOutputIndex<'_>>; 4],
    replacements: &[(&str, &str, &str)],
) -> Prompt {
    let mut result = prompt.clone();
    apply_provider_read_outputs(&mut result, indexes, replacements);
    result
}

fn apply_provider_read_outputs(
    prompt: &mut Prompt,
    indexes: &[Arc<ReadOutputIndex<'_>>; 4],
    replacements: &[(&str, &str, &str)],
) {
    use codex_protocol::models::FunctionCallOutputBody;
    let mut slots = [
        Some(std::mem::take(&mut prompt.input)),
        Some(std::mem::take(&mut prompt.stable_context_fallback_input)),
        Some(std::mem::take(&mut prompt.tool_history_fallback_input)),
        Some(std::mem::take(&mut prompt.stable_context_tool_history_fallback_input)),
    ];
    let mut completed = std::array::from_fn::<_, 4, _>(|_| Arc::<[ResponseItem]>::default());
    for i in 0..slots.len() {
        let Some(mut input) = slots[i].take() else { continue; };
        let mut alias = [false; 4];
        for j in i + 1..slots.len() {
            if slots[j].as_ref().is_some_and(|other| Arc::ptr_eq(other, &input)) {
                let _ = slots[j].take();
                alias[j] = true;
            }
        }
        for &(call_id, original, replacement) in replacements {
            if let Some((index, text)) = indexes[i].get(call_id).copied().flatten()
                && text == original
                && let ResponseItem::FunctionCallOutput { output, .. } = &mut Arc::make_mut(&mut input)[index]
            {
                output.body = FunctionCallOutputBody::Text(replacement.to_owned());
            }
        }
        for j in i + 1..alias.len() {
            if alias[j] { completed[j] = Arc::clone(&input); }
        }
        completed[i] = input;
    }
    [prompt.input, prompt.stable_context_fallback_input, prompt.tool_history_fallback_input,
        prompt.stable_context_tool_history_fallback_input] = completed;
    prompt.digests.history = None;
}

fn read_offer_replacement(entry: &ProviderReadOffer) -> (&str, &str, &str) {
    (entry.call_id.as_str(), entry.full.as_str(), entry.offer.as_str())
}

pub(super) async fn choose_provider_read_prompt(
    sess: &Session,
    turn: &TurnContext,
    prompt: &Prompt,
) -> (Option<Prompt>, Option<PreparedPromptAdmission>) {
    // No recovery call can run under tool_choice=none, including for offers
    // accepted on earlier requests. Re-admit the unprojected prompt instead.
    if prompt.tool_calls_disabled {
        return (None, None);
    }
    let Some(offers) = turn.extension_data.get::<ProviderReadOffers>() else {
        return (None, None);
    };
    let offers = offers.snapshot();
    let indexes = provider_read_indexes(prompt);
    let (mut selected, mut candidates) = (Vec::new(), Vec::new());
    for (entry, pinned) in &offers {
        if !indexes[0].get(entry.call_id.as_str()).copied().flatten()
            .is_some_and(|(_, text)| text == entry.full)
        {
            continue;
        }
        if *pinned {
            selected.push(entry.as_ref());
        } else {
            candidates.push(entry.as_ref());
        }
    }
    if selected.is_empty() && candidates.is_empty() {
        return (None, None);
    }
    let baseline = (!selected.is_empty()).then(|| {
        let replacements = selected.into_iter().map(read_offer_replacement).collect::<Vec<_>>();
        project_provider_read_outputs(prompt, &indexes, &replacements)
    });
    if candidates.is_empty() {
        return (baseline, None);
    }
    let baseline_admission = prepared_prompt_admission(sess, turn, baseline.as_ref().unwrap_or(prompt)).await;
    if baseline_admission.fits {
        return (baseline, Some(baseline_admission));
    }
    // Preserve as much inline coverage as possible without speculating about
    // final token costs. Try the largest available savings first, then admit
    // only an actually fitting prepared representation.
    candidates.sort_by_key(|entry| std::cmp::Reverse(entry.full.len() - entry.offer.len()));
    let eligible_count = candidates.len();
    let mut trial = baseline.as_ref().unwrap_or(prompt).clone();
    let mut next = 0;
    while next < eligible_count {
        // Keep the bounded prefix trials; the last trial covers all remaining
        // verified offers instead of rejecting a potentially fitting prompt.
        let end = if next + 1 == MAX_PROMPT_OFFER_TRIALS { eligible_count } else { next + 1 };
        let replacements = candidates[next..end].iter().map(|entry| read_offer_replacement(entry)).collect::<Vec<_>>();
        apply_provider_read_outputs(&mut trial, &indexes, &replacements);
        next = end;
        let admission = prepared_prompt_admission(sess, turn, &trial).await;
        if admission.fits {
            return (Some(trial), Some(admission));
        }
        if next == eligible_count && tracing::enabled!(tracing::Level::TRACE) {
            // This trial includes every verified offer. Fixed sibling results,
            // failure details and notices remain part of the measured input.
            let mandatory_effective_bytes = trial
                .get_formatted_admission_views()
                .iter()
                .filter_map(|input| serde_json::to_vec(input).ok())
                .map(|bytes| bytes.len())
                .max();
            if let Some(mandatory_effective_bytes) = mandatory_effective_bytes {
                trace!(target: "codex_core::session::turn",
                    reason = "mandatory_envelope_does_not_fit",
                    mandatory_effective_bytes,
                    mandatory_total_tokens = admission.calibrated.total_tokens,
                    mandatory_scope_tokens = admission.calibrated.auto_compact_scope_tokens,
                    eligible_count,
                    "prepared provider read delivery cannot avoid context pressure"
                );
            }
        }
    }
    // Do not send a degraded representation that cannot avoid pressure.
    // The ordinary refusal/retirement/compaction path owns this case.
    (baseline, Some(baseline_admission))
}

pub(super) struct PreparedPromptAdmission {
    pub(super) fits: bool,
    pub(super) local: ProjectedPromptPressure,
    calibrated: ProjectedPromptPressure,
}

pub(super) async fn prepared_prompt_admission(
    sess: &Session,
    turn: &TurnContext,
    prompt: &Prompt,
) -> PreparedPromptAdmission {
    let PromptTokenEstimates {
        local_tokens,
        calibrated_tokens: total,
    } = prompt_token_estimates(sess, turn, prompt).await;
    let (scope, local_scope) = match turn.config.model_auto_compact_token_limit_scope {
        AutoCompactTokenLimitScope::Total => (total, local_tokens),
        // The window's first server-observed request input is its prefix. Until one is
        // observed, the admitted request establishes it: an estimated baseline covers
        // history only, so subtracting it from this full prepared request would charge
        // tool schemas, notices and pending input as body growth. Pre-sampling planning
        // checks pending input against that estimate, and the total-window ceiling below
        // still applies.
        AutoCompactTokenLimitScope::BodyAfterPrefix => {
            let server_prefill = sess
                .state
                .lock()
                .await
                .auto_compact_window_server_observed_prefill();
            (
                server_prefill.map_or(0, |prefill| total.saturating_sub(prefill)),
                server_prefill.map_or(0, |prefill| local_tokens.saturating_sub(prefill)),
            )
        }
    };
    let (full_context_window_limit_reached, token_limit_reached) =
        context_window::prepared_context_window_limits_reached(turn, total, scope);
    // A selected one-request waiver preserves normal tool capability. Recheck
    // the reserve against the immutable prepared prompt, never just the prior receipt.
    let soft_limit_waived = prompt.soft_limit_waiver
        && can_defer_compaction_once(true, total.max(local_tokens), turn.model_context_window());
    PreparedPromptAdmission {
        fits: !(full_context_window_limit_reached
            || (token_limit_reached && !prompt.tool_calls_disabled && !soft_limit_waived)),
        local: ProjectedPromptPressure { total_tokens: local_tokens, auto_compact_scope_tokens: local_scope },
        calibrated: ProjectedPromptPressure { total_tokens: total, auto_compact_scope_tokens: scope },
    }
}

/// Admit immutable prepared inputs, including their eligible full-reseed representations.
pub(super) async fn admit_prepared_prompt(
    sess: &Session,
    turn: &TurnContext,
    prompt: &Prompt,
    computed_admission: Option<PreparedPromptAdmission>,
    terminal_read_projection: bool,
) -> CodexResult<()> {
    if !turn.model_info
        .input_modalities
        .contains(&codex_protocol::openai_models::InputModality::Image)
    {
        let image_count = crate::image_preparation::image_input_count(&prompt.input);
        if image_count != 0 {
            return Err(CodexErr::Fatal(format!(
                "Model {} cannot receive the {image_count} required image attachment(s). Select an image-capable model before continuing.",
                turn.model_info.slug,
            )));
        }
    }
    let admission = match computed_admission {
        Some(admission) => admission,
        None => prepared_prompt_admission(sess, turn, prompt).await,
    };
    if !admission.fits {
        // The turn relieves this projection instead of treating the refusal as
        // a provider overflow.
        if terminal_read_projection {
            info!(target: "codex_core::session::turn",
                cause = "projected_prompt_exceeds_window",
                prompt_budget_verdict = "exceeded",
                recovery_route = "context_relief",
                "terminal read prompt refused by full-window admission",
            );
        }
        let requires_compaction = terminal_read_projection || (prompt.tool_calls_disabled
            && turn.extension_data.get::<ProviderReadOffers>().is_some_and(|offers| {
                [
                    &prompt.input,
                    &prompt.stable_context_fallback_input,
                    &prompt.tool_history_fallback_input,
                    &prompt.stable_context_tool_history_fallback_input,
                ]
                .into_iter()
                .any(|input| offers.applies_to(input))
            }));
        turn.extension_data.insert(AdmissionRefusedProjection {
            // Keep the crossing that refused dispatch, including an upward
            // calibration. A rewrite can also invalidate a downward calibration,
            // so relief must clear the local projection as well.
            pressure: ProjectedPromptPressure {
                total_tokens: admission.calibrated.total_tokens.max(admission.local.total_tokens),
                auto_compact_scope_tokens: admission
                    .calibrated
                    .auto_compact_scope_tokens
                    .max(admission.local.auto_compact_scope_tokens),
            },
            requires_compaction,
        });
        return Err(CodexErr::ContextWindowExceeded);
    }
    Ok(())
}
