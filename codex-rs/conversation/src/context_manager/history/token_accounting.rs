use super::ContextManager;
use super::HypotheticalSamplingEstimate;
use super::is_user_turn_boundary;
use super::ItemTokenEstimateCacheNamespace;
use super::ItemTokenEstimateProjection;
use super::preparation::restored_user_image_projection;
use super::PreparedHistoryPolicy;
use super::SamplingHistoryExtent;
use super::weak_ptr_eq_arc;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::InputModality;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TokenUsageInfo;
use codex_utils_output_truncation::approx_token_count;
use crate::context_manager::estimates::estimate_item_token_count;
use crate::context_manager::normalize;
use crate::stable_context::StableContextTarget;
use crate::tool_history::item_call_id;
use crate::tool_history::ToolHistoryState;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;

impl ContextManager {
    // Estimate token usage using byte-based heuristics from the truncation helpers.
    // This is a coarse estimate, not a tokenizer-accurate count or a guaranteed lower bound.
    pub fn estimate_token_count(&self, input_modalities: &[InputModality], base_instructions: &BaseInstructions) -> Option<i64> {
        self.estimate_prepared_token_count_with_base_instructions(input_modalities, base_instructions)
    }

    pub fn estimate_prepared_token_count_with_base_instructions(
        &self,
        input_modalities: &[InputModality],
        base_instructions: &BaseInstructions,
    ) -> Option<i64> {
        self.estimate_projected_prompt_token_count(input_modalities, base_instructions)
    }

    /// Estimate the sampling history actually sent, including appended notices.
    /// A hypothetical receipt projection would hide genuine context pressure.
    fn estimate_projected_prompt_token_count(
        &self,
        input_modalities: &[InputModality],
        base_instructions: &BaseInstructions,
    ) -> Option<i64> {
        let (prepared_items, projection) = self.prepare_for_sampling_estimate(input_modalities);
        let (projected, tail) = self.sampling_items_for_estimate(&prepared_items);
        self.estimate_projected_items_token_count(
            &prepared_items,
            &projected,
            tail,
            base_instructions,
            projection,
        )
    }

    fn prepare_for_sampling_estimate(
        &self,
        input_modalities: &[InputModality],
    ) -> (Arc<[ResponseItem]>, ItemTokenEstimateProjection) {
        let policy = self.prepared_history_policy(input_modalities, StableContextTarget::Sampling);
        let hypothetical_items = self.hypothetical_sampling_estimate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|entry| {
                entry.projection_revision == self.projection_revision
                    && entry.policy == policy
                    && weak_ptr_eq_arc(&entry.source_items, &self.items)
            })
            .map(|entry| Arc::clone(&entry.items));
        if let Some(items) = hypothetical_items {
            return (items, ItemTokenEstimateProjection::Hypothetical(policy));
        }

        // Budgets can be computed while a call is still running. Its synthetic
        // result is not a history append: don't let this short-lived source
        // overwrite the live entry waiting to append the real result.
        let mut source = self.clone();
        let hypothetical = normalize::pair_in_flight_calls_for_estimate(&mut source.items);
        if hypothetical {
            source.prepared_history = Arc::new(StdMutex::new(None));
        }
        // Estimates need only the projected items. Do not pin a second
        // reference to the scratch history and force normalization to copy it.
        let items = source.prepare_history_projection(policy).items.shared();
        if hypothetical {
            *self.hypothetical_sampling_estimate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(HypotheticalSamplingEstimate {
                    source_items: Arc::downgrade(&self.items),
                    projection_revision: self.projection_revision,
                    policy,
                    items: Arc::clone(&items),
                });
            (items, ItemTokenEstimateProjection::Hypothetical(policy))
        } else {
            (items, ItemTokenEstimateProjection::Prepared(policy))
        }
    }

    // Keep the anchored projection shared and borrow its appended source tail.
    // The estimator traverses both segments in one projected-position space.
    fn sampling_items_for_estimate<'a>(
        &self,
        items: &'a Arc<[ResponseItem]>,
    ) -> (Arc<[ResponseItem]>, &'a [ResponseItem]) {
        // Snapshot only the shared slices needed by the estimate. Prefix checks
        // and checkpoint projection must not hold the sampling anchor lock.
        let anchor = self
            .sampling_projection_anchor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|entry| {
                (
                    Arc::clone(&entry.anchor.prepared_items),
                    Arc::clone(&entry.anchor.projection.items),
                )
            });
        // A checkpoint after the anchor makes sampling re-project (see
        // project_continuation); estimate that prompt,
        // or the pins that relieve pressure would not count against it.
        if let Some((prepared, projected)) = anchor
            && (Arc::ptr_eq(items, &prepared) || items.starts_with(&prepared))
        {
            let tail = &items[prepared.len()..];
            if !ToolHistoryState::has_phase_checkpoint(tail) {
                return (projected, tail);
            }
        }
        if ToolHistoryState::has_phase_checkpoint(items) {
            return (self.tool_history.apply_checkpoint_pins(items), &[]);
        }
        (Arc::clone(items), &[])
    }

    /// Compare the normalized projection used for sampling estimation.
    /// Only the capture of the actual wire certifies the measured effect.
    pub fn shared_retirement_sampling_prefix_items(
        &self,
        revised: &Self,
        input_modalities: &[InputModality],
    ) -> usize {
        let project = |source: &Self| {
            source
                .prepare_for_sampling_estimate(input_modalities)
                .0
        };
        let before = project(self);
        let after = project(revised);
        let (base, base_tail) = self.sampling_items_for_estimate(&before);
        let (candidate, candidate_tail) = revised.sampling_items_for_estimate(&after);
        base.iter().chain(base_tail)
            .zip(candidate.iter().chain(candidate_tail))
            .take_while(|(a, b)| a == b)
            .count()
    }

    /// Estimate (shared prefix items, total tokens, divergent suffix tokens)
    /// in the same sampling projection used for context-window estimates.
    /// This is a local comparison, not evidence of a provider cache hit.
    pub fn retirement_sampling_rewrite(
        &self,
        revised: &Self,
        input_modalities: &[InputModality],
    ) -> (usize, u64, u64) {
        let before = self
            .prepare_for_sampling_estimate(input_modalities)
            .0;
        let after = revised
            .prepare_for_sampling_estimate(input_modalities)
            .0;
        let (base, base_tail) = self.sampling_items_for_estimate(&before);
        let (candidate, candidate_tail) = revised.sampling_items_for_estimate(&after);
        let after = candidate.iter().chain(candidate_tail);
        let shared = after
            .clone()
            .zip(base.iter().chain(base_tail))
            .take_while(|(a, b)| a == b)
            .count();
        let (mut total, mut suffix) = (0_u64, 0_u64);
        for (index, item) in after.enumerate() {
            let tokens = revised.estimate_history_item_tokens(item) as u64;
            total = total.saturating_add(tokens);
            if index >= shared {
                suffix = suffix.saturating_add(tokens);
            }
        }
        (shared, total, suffix)
    }

    /// Sums the projected prompt from the per-position cache of its source
    /// items. The projection keeps source order, replaces outputs in place,
    /// removes budget-dropped pairs, and appends notices, so every projected
    /// item either equals a source item, whose cached estimate is reused, or
    /// is a receipt or notice that is measured directly. Projected items are
    /// never cached by position: tool-history mutations change them without
    /// advancing the projection revision that keys the cache.
    fn estimate_projected_items_token_count(
        &self,
        source_items: &Arc<[ResponseItem]>,
        projected_items: &Arc<[ResponseItem]>,
        projected_tail: &[ResponseItem],
        base_instructions: &BaseInstructions,
        projection: ItemTokenEstimateProjection,
    ) -> Option<i64> {
        let base_tokens =
            i64::try_from(approx_token_count(&base_instructions.text)).unwrap_or(i64::MAX);
        // No ResponseItem carries authoritative task completion, so sampling
        // retains active reasoning even across a pending user boundary.
        let projected = projected_items.iter().chain(projected_tail);
        let unchanged = projected_tail.is_empty() && Arc::ptr_eq(source_items, projected_items);
        let mut retained = Vec::with_capacity(
            projected_items.len().saturating_add(projected_tail.len()),
        );
        let mut introduced_tokens = 0i64;
        let mut source_index = 0usize;
        for (projected_index, item) in projected.enumerate() {
            if unchanged {
                retained.push((projected_index, item));
                continue;
            }
            // Skip source items the projection removed until this item's
            // source position, or its in-place replacement, is reached.
            let source_position = loop {
                let Some(source) = source_items.get(source_index) else {
                    break None;
                };
                if source == item {
                    break Some(source_index);
                }
                let replaced_in_place = matches!(
                    (item_call_id(source), item_call_id(item)),
                    (Some(source_call_id), Some(call_id)) if source_call_id == call_id
                );
                source_index = source_index.saturating_add(1);
                if replaced_in_place {
                    break None;
                }
            };
            if let Some(position) = source_position {
                source_index = position.saturating_add(1);
            }
            match source_position {
                Some(position) => retained.push((position, item)),
                None => {
                    introduced_tokens =
                        introduced_tokens.saturating_add(self.estimate_history_item_tokens(item));
                }
            }
        }
        let retained_tokens =
            self.estimate_indexed_items_token_count_cached(retained.into_iter(), projection);
        Some(
            base_tokens
                .saturating_add(retained_tokens)
                .saturating_add(introduced_tokens),
        )
    }

    fn estimate_indexed_items_token_count_cached<'a>(
        &self,
        items: impl Iterator<Item = (usize, &'a ResponseItem)>,
        projection: ItemTokenEstimateProjection,
    ) -> i64 {
        // Positions are stable within a projection revision, including items
        // without protocol IDs. Rewrites invalidate the namespace; safe appends
        // carry only unchanged prefix entries forward.
        // Raw history and prepared projections may share item IDs but contain
        // different content, so their estimates must use separate namespaces.
        // A synthetic result can shift positions without changing the raw
        // history revision. Its estimates cannot share real prompt positions.
        let (projection_kind, policy) = match projection {
            ItemTokenEstimateProjection::Raw => (0, None),
            ItemTokenEstimateProjection::Prepared(policy) => (1, Some(policy)),
            ItemTokenEstimateProjection::Hypothetical(policy) => (2, Some(policy)),
        };
        let policy_version = policy.map_or(0, |policy| policy.version);
        let supports_images = policy.is_some_and(|policy| policy.supports_images);
        let stable_context_target =
            u8::from(policy.is_some_and(|policy| {
                policy.stable_context_target == StableContextTarget::Sampling
            }));
        let namespace = ItemTokenEstimateCacheNamespace {
            history_version: self.history_version,
            projection_revision: self.projection_revision,
            projection_kind,
            policy_version,
            supports_images,
            stable_context_target,
            pressure_reasoning_retirement: policy
                .is_some_and(|policy| policy.pressure_reasoning_retirement),
        };
        let estimates = self
            .item_token_estimates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cached = estimates.get(&namespace);
        let mut total = 0i64;
        let mut missing = Vec::new();
        let mut reasoning = Vec::new();
        for (index, item) in items {
            // A usage receipt may arrive after a position was first priced,
            // without a change to the history or projection revision.
            if matches!(item, ResponseItem::Reasoning { .. }) {
                reasoning.push(item);
                continue;
            }
            if let Some(estimate) = cached.and_then(|cached| cached.get(&index)) {
                total = total.saturating_add(*estimate);
            } else {
                missing.push((index, item));
            }
        }
        drop(estimates);
        for item in reasoning {
            total = total.saturating_add(self.estimate_history_item_tokens(item));
        }

        // Hits require one lock and one namespace lookup for the entire pass.
        // Keep potentially expensive image estimation outside the shared lock.
        if missing.is_empty() {
            return total;
        }
        let missing = missing
            .into_iter()
            .map(|(index, item)| (index, estimate_item_token_count(item)))
            .collect::<Vec<_>>();
        let mut estimates = self
            .item_token_estimates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cached = estimates.entry(namespace).or_default();
        for (index, estimate) in missing {
            total = total.saturating_add(estimate);
            cached.insert(index, estimate);
        }
        total
    }



    pub fn estimate_items_token_count_with_base_instructions(
        items: &[ResponseItem],
        base_instructions: &BaseInstructions,
    ) -> Option<i64> {
        Self::estimate_prefix_tokens(items, base_instructions, /*supports_images*/ true)
    }

    pub fn estimate_prefix_tokens_for_modalities(
        items: &[ResponseItem],
        base_instructions: &BaseInstructions,
        input_modalities: &[InputModality],
    ) -> Option<i64> {
        Self::estimate_prefix_tokens(
            items,
            base_instructions,
            input_modalities.contains(&InputModality::Image),
        )
    }

    fn estimate_prefix_tokens(
        items: &[ResponseItem],
        base_instructions: &BaseInstructions,
        supports_images: bool,
    ) -> Option<i64> {
        let base_tokens =
            i64::try_from(approx_token_count(&base_instructions.text)).unwrap_or(i64::MAX);

        let items_tokens = items
            .iter()
            .map(|item| {
                if !supports_images
                    && let Some(projected) = restored_user_image_projection(item)
                {
                    return estimate_item_token_count(&projected);
                }
                estimate_item_token_count(item)
            })
            .fold(0i64, i64::saturating_add);

        Some(base_tokens.saturating_add(items_tokens))
    }

    pub fn update_token_info(
        &mut self,
        usage: &TokenUsage,
        model_context_window: Option<i64>,
        sent_history: Option<SamplingHistoryExtent>,
    ) {
        self.token_info = TokenUsageInfo::new_or_append(
            &self.token_info,
            &Some(usage.clone()),
            model_context_window,
        );
        self.acknowledged_model_end = None;
        if usage.known_total().is_some() {
            self.forced_context_floor = None;
            self.acknowledged_model_end =
                sent_history.and_then(|sent| self.acknowledged_sampling_end(sent));
            if let (Some(sent), Some(end)) = (sent_history, self.acknowledged_model_end) {
                self.reasoning_estimates.observe(&self.items[sent.item_count..end], usage);
            }
        }
    }

    fn acknowledged_sampling_end(&self, sent: SamplingHistoryExtent) -> Option<usize> {
        if sent.history_version != self.history_version {
            return None;
        }
        let appended = self.items.get(sent.item_count..)?;
        Some(sent.item_count + response_prefix_len(appended)?)
    }

    // These are local items added after the most recent model-emitted item.
    // They are not reflected in `last_token_usage.total_tokens`.
    fn items_after_last_model_generated_item(&self) -> &[ResponseItem] {
        let start = self.last_model_generated_end().unwrap_or(self.items.len());
        &self.items[start..]
    }

    fn last_model_generated_end(&self) -> Option<usize> {
        self.items.iter().rposition(is_model_generated_item).map(|index| index + 1)
    }

    /// Returns the active model-visible context estimate. Resolved reasoning is
    /// absent from outgoing prompts and must not be restored to server usage.
    pub fn get_total_token_usage(
        &self,
        _server_reasoning_included: bool,
        base_instructions: &BaseInstructions,
    ) -> i64 {
        self.get_total_token_usage_for_modalities(
            base_instructions,
            &[InputModality::Text, InputModality::Image],
        )
    }

    pub fn get_total_token_usage_for_modalities(
        &self,
        base_instructions: &BaseInstructions,
        input_modalities: &[InputModality],
    ) -> i64 {
        if self.forced_context_floor.is_some() || self.requires_local_context_estimate() {
            // Server usage is stale across an instruction boundary, so estimate
            // the whole history that sampling will actually send.
            return self
                .estimate_prepared_token_count_with_base_instructions(
                    input_modalities,
                    base_instructions,
                )
                .unwrap_or(0)
                .max(self.forced_context_floor.unwrap_or(0));
        }

        let last_tokens = self
            .token_info
            .as_ref()
            .map(TokenUsageInfo::context_tokens)
            .unwrap_or(0);
        let tail_start = self.acknowledged_model_end.unwrap_or(self.items.len());
        let unacknowledged_tokens = self
            .estimate_indexed_items_token_count_cached(
                self.items[tail_start..]
                    .iter()
                    .enumerate()
                    .map(|(index, item)| (tail_start + index, item)),
                ItemTokenEstimateProjection::Raw,
            );
        last_tokens.saturating_add(unacknowledged_tokens)
    }

    fn requires_local_context_estimate(&self) -> bool {
        let Some(tail_start) = self.acknowledged_model_end else {
            return true;
        };
        let local_tail_contains_instruction_boundary =
            self.items[tail_start..].iter().any(is_user_turn_boundary);
        local_tail_contains_instruction_boundary
            || self
                .token_info
                .as_ref()
                .is_none_or(|info| info.estimated_context_tokens.is_some()
                    || info.last_token_usage.known_total().is_none())
    }

    /// A complete local projection is not itself a measured lower bound.
    /// Only use this after independently matching the provider prompt prefix;
    /// the bound estimate already prices its entire unacknowledged suffix.
    pub fn measured_projection_floor(&self, active: i64) -> i64 {
        if !self.requires_local_context_estimate() && self.forced_context_floor.is_none() {
            return active;
        }
        self.forced_context_floor.unwrap_or(0).max(
            self.token_info.as_ref()
                .and_then(|info| info.last_token_usage.known_total())
                .unwrap_or(0),
        )
    }

    /// Preview the same sampling and fallback representations as dispatch.
    /// An uncommitted plan must not advance the real continuation anchor.
    pub fn preview_sampling_prompt(mut self, modalities: &[InputModality]) -> super::PreparedPromptInput {
        let anchor = self.sampling_projection_anchor.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        self.sampling_projection_anchor = Arc::new(StdMutex::new(anchor));
        self.prepare_for_sampling_prompt(modalities)
    }

    /// Share sampling preparation/projection between active and future-user
    /// estimates. A pending user message is not authoritative completion evidence.
    pub fn projected_token_estimates(
        &self,
        base_instructions: &BaseInstructions,
        input_modalities: &[InputModality],
        _pending_user_boundary: bool,
    ) -> (i64, Option<i64>) {
        let (source, projection) = self.prepare_for_sampling_estimate(input_modalities);
        let (projected, tail) = self.sampling_items_for_estimate(&source);
        let committed = self.estimate_projected_items_token_count(
            &source,
            &projected,
            tail,
            base_instructions,
            projection,
        );
        let active = if self.forced_context_floor.is_some() || self.requires_local_context_estimate() {
            committed.unwrap_or(0).max(self.forced_context_floor.unwrap_or(0))
        } else {
            self.get_total_token_usage_for_modalities(base_instructions, input_modalities)
        };
        (active, committed)
    }

    pub fn estimated_tokens_after_last_model_generated_item(&self) -> i64 {
        self.items_after_last_model_generated_item()
            .iter()
            .map(|item| self.estimate_history_item_tokens(item))
            .fold(0i64, i64::saturating_add)
    }

    pub(super) fn advance_item_token_estimates_for_append(
        &self,
        previous_revision: u64,
        preserved_policy: Option<PreparedHistoryPolicy>,
    ) {
        let raw_tail_start = self.acknowledged_model_end;
        let mut estimates = self
            .item_token_estimates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut current = HashMap::with_capacity(estimates.len());
        for (mut namespace, mut item_estimates) in estimates.drain() {
            if namespace.history_version != self.history_version
                || namespace.projection_revision != previous_revision
            {
                continue;
            }
            if namespace.projection_kind == 0 {
                // Only an accepted live receipt can advance the acknowledged tail.
                if let Some(tail_start) = raw_tail_start {
                    item_estimates.retain(|index, _| *index >= tail_start);
                }
            } else if !preserved_policy.is_some_and(|policy| {
                namespace.projection_kind == 1
                    && namespace.policy_version == policy.version
                    && namespace.supports_images == policy.supports_images
                    && namespace.stable_context_target
                        == u8::from(policy.stable_context_target == StableContextTarget::Sampling)
                    && namespace.pressure_reasoning_retirement == policy.pressure_reasoning_retirement
            }) {
                continue;
            }
            if !item_estimates.is_empty() {
                namespace.projection_revision = self.projection_revision;
                current.insert(namespace, item_estimates);
            }
        }
        *estimates = current;
    }
}

// Interleaved local injections prevent both live and restored usage from
// establishing a single response prefix. Trailing tool outputs are allowed.
pub(super) fn response_prefix_len(appended: &[ResponseItem]) -> Option<usize> {
    let end = appended.iter().take_while(|item| is_model_generated_item(item)).count();
    (!appended[end..].iter().any(is_model_generated_item)).then_some(end)
}

fn is_model_generated_item(item: &ResponseItem) -> bool {
    match item {
        ResponseItem::Message { role, .. } => role == "assistant",
        ResponseItem::Reasoning { .. }
        | ResponseItem::FunctionCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::ImageGenerationCall { .. }
        | ResponseItem::CustomToolCall { .. }
        | ResponseItem::Compaction { .. } => true,
        ResponseItem::ConfigurationUpdate { .. } | ResponseItem::CompactionTrigger { .. } => false,
        ResponseItem::AdditionalTools { .. }
        | ResponseItem::FunctionCallOutput { .. }
        | ResponseItem::ToolSearchOutput { .. }
        | ResponseItem::CustomToolCallOutput { .. }
        | ResponseItem::AgentMessage { .. }
        | ResponseItem::Other => false,
    }
}
