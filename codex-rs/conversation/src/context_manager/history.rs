mod preparation;
mod prepared_cache;
mod reasoning_estimates;
mod recording;
mod retirement;
mod token_accounting;

pub use recording::truncate_function_output_payload;

use preparation::SamplingProjectionCacheEntry;
use prepared_cache::PendingPreparedAppend;
use prepared_cache::PreparedHistoryFingerprint;
use prepared_cache::PreparedPromptItems;
use reasoning_estimates::ReasoningEstimates;
use recording::ToolCallClassificationIndex;
use crate::context::ContextualUserFragment;
use crate::context::PromptProvenanceSidecar;
use crate::context::world_state::WorldState;
use crate::context::world_state::WorldStateSnapshot;
use crate::event_mapping::has_non_contextual_dev_message_content;
use crate::event_mapping::is_contextual_dev_message_content;
use crate::event_mapping::is_contextual_user_message;
use crate::stable_context::StableContextManifest;
use crate::stable_context::StableContextTarget;
use crate::tool_history::ModelGenerationId;
use crate::tool_history::ToolHistoryState;
use crate::tool_history::ToolHistorySubstitution;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ReasoningGenerationItem;
use codex_protocol::protocol::TokenUsageInfo;
use codex_protocol::protocol::TurnContextItem;
use codex_protocol::protocol::WorldStateItem;
use serde::Serialize;
use std::collections::VecDeque;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::Weak;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreparedHistoryPolicy {
    version: u16,
    supports_images: bool,
    stable_context_target: StableContextTarget,
    pressure_reasoning_retirement: bool,
}

pub type SharedPromptProjections = [Arc<[ResponseItem]>; 4];

/// Immutable preparation inputs for offline retirement/request reconstruction.
/// This sidecar never enters a provider prompt or mutates the live ledger.
#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub struct SamplingReplaySnapshot {
    pub canonical_history: Arc<Vec<ResponseItem>>,
    pub tool_history_state: Arc<ToolHistoryState>,
    // Only a live receipt can supply this estimate. Deserialized snapshots
    // use the ordinary fallback, never untrusted token counts.
    #[serde(skip)]
    reasoning_estimates: ReasoningEstimates,
}

#[derive(Clone, Debug)]
pub struct PreparedPromptInput {
    projection: PreparedHistoryProjection,
    replay_snapshot: SamplingReplaySnapshot,
    history_extent: SamplingHistoryExtent,
}

/// Canonical history position at sampling preparation, before projection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SamplingHistoryExtent {
    history_version: u64,
    item_count: usize,
}

// Cache the prepared projection without pinning the canonical transcript or ledger.
#[derive(Clone, Debug)]
struct PreparedHistoryProjection {
    items: PreparedPromptItems,
    fallback_items: PreparedPromptItems,
    unreplaced_items: PreparedPromptItems,
    unreplaced_fallback_items: PreparedPromptItems,
    tool_history_substitutions: Arc<[ToolHistorySubstitution]>,
    fallback_tool_history_substitutions: Arc<[ToolHistorySubstitution]>,
    stable_context_manifest: StableContextManifest,
    prompt_provenance: PromptProvenanceSidecar,
    fingerprint: Option<PreparedHistoryFingerprint>,
    omitted_restored_user_images: bool,
    policy: PreparedHistoryPolicy,
}

impl PreparedPromptInput {
    pub fn omitted_restored_user_images(&self) -> bool {
        self.projection.omitted_restored_user_images
    }

    pub fn history_extent(&self) -> SamplingHistoryExtent {
        self.history_extent
    }

    pub fn sampling_replay_snapshot(&self) -> SamplingReplaySnapshot {
        self.replay_snapshot.clone()
    }

    pub fn items(&self) -> &[ResponseItem] {
        self.projection.items.as_slice()
    }

    pub fn shared_items(&self) -> Arc<[ResponseItem]> {
        self.projection.items.shared()
    }

    pub fn shared_fallback_items(&self) -> Arc<[ResponseItem]> {
        self.projection.fallback_items.shared()
    }



    pub fn tool_history_substitutions(&self) -> Arc<[ToolHistorySubstitution]> {
        Arc::clone(&self.projection.tool_history_substitutions)
    }

    pub fn fallback_tool_history_substitutions(&self) -> Arc<[ToolHistorySubstitution]> {
        Arc::clone(&self.projection.fallback_tool_history_substitutions)
    }

    pub fn stable_context_manifest(&self) -> &StableContextManifest {
        &self.projection.stable_context_manifest
    }

    pub fn prompt_provenance(&self) -> &PromptProvenanceSidecar {
        &self.projection.prompt_provenance
    }

    pub fn fingerprint(&self) -> Option<[u8; 32]> {
        self.projection
            .fingerprint
            .as_ref()
            .map(|fingerprint| fingerprint.digest)
    }

    /// The four representations in `Prompt` input order: items, stable-context
    /// fallback, tool-history fallback, and both fallbacks. Acknowledged
    /// tool-search schemas keep their bytes because they are part of the cached
    /// prefix. Projections sharing storage share one flattened copy, which is
    /// also the one retry bookkeeping holds.
    pub fn shared_prompt_projections(&self) -> SharedPromptProjections {
        [
            self.projection.items.shared(),
            self.projection.fallback_items.shared(),
            self.projection.unreplaced_items.shared(),
            self.projection.unreplaced_fallback_items.shared(),
        ]
    }
}

#[derive(Clone, Debug)]
struct PreparedHistoryCacheEntry {
    source_items: Weak<Vec<ResponseItem>>,
    projection_revision: u64,
    prepared: PreparedHistoryProjection,
    append_safe: bool,
    pending_source_items: Option<Weak<Vec<ResponseItem>>>,
    pending_append: Option<PendingPreparedAppend>,
}

#[derive(Clone, Debug)]
struct HypotheticalSamplingEstimate {
    source_items: Weak<Vec<ResponseItem>>,
    projection_revision: u64,
    policy: PreparedHistoryPolicy,
    items: Arc<[ResponseItem]>,
}

#[derive(Clone, Copy)]
enum PreparedAppendSource {
    Prepared,
    Pending,
}

#[derive(Clone, Copy)]
enum ItemTokenEstimateProjection {
    Raw,
    Prepared(PreparedHistoryPolicy),
    Hypothetical(PreparedHistoryPolicy),
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct ItemTokenEstimateCacheNamespace {
    history_version: u64,
    projection_revision: u64,
    projection_kind: u8,
    policy_version: u16,
    supports_images: bool,
    stable_context_target: u8,
    pressure_reasoning_retirement: bool,
}

#[derive(Debug, Clone, Default)]
enum RealizedContextBaseline {
    Known(Arc<TurnContextItem>),
    #[default]
    Unknown,
}

/// Transcript of thread history
#[derive(Debug, Clone, Default)]
pub struct ContextManager {
    /// The oldest items are at the beginning of the vector.
    /// Snapshots share the vector until a caller needs to mutate it, avoiding
    /// deep copies while session state is locked.
    items: Arc<Vec<ResponseItem>>,
    /// Bumped whenever history is rewritten, such as compaction or rollback.
    history_version: u64,
    projection_revision: u64,
    tool_history: Arc<ToolHistoryState>,
    tool_call_classes: Arc<StdMutex<ToolCallClassificationIndex>>,
    prepared_history: Arc<StdMutex<Option<PreparedHistoryCacheEntry>>>,
    hypothetical_sampling_estimate: Arc<StdMutex<Option<HypotheticalSamplingEstimate>>>,
    /// One items-only normalization result; never supplies sampling provenance.
    /// The tool-history projection sent by the latest sampling request of the
    /// current turn. Continuation requests extend it so their input keeps the
    /// previous request as an exact prefix; compaction,
    /// rollback, or replaced tool-history state starts over. Shared like the
    /// prepared cache so a prompt prepared from a snapshot publishes it back.
    sampling_projection_anchor: Arc<StdMutex<Option<SamplingProjectionCacheEntry>>>,
    item_token_estimates:
        Arc<StdMutex<HashMap<ItemTokenEstimateCacheNamespace, HashMap<usize, i64>>>>,
    /// Diagnostic tokenizer counts by immutable raw output position. No output
    /// bytes are retained by this cache.
    tool_result_token_counts: Arc<StdMutex<HashMap<usize, u64>>>,
    token_info: Option<TokenUsageInfo>,
    /// Provider overflow is stronger evidence than a local projected count.
    forced_context_floor: Option<i64>,
    /// End of the canonical prefix acknowledged by the last live receipt.
    /// History replacement and legacy restore leave this position unknown.
    acknowledged_model_end: Option<usize>,
    /// Reference context snapshot used for diffing and producing model-visible
    /// settings update items.
    ///
    /// This is the baseline for the next regular model turn, and may already
    /// match the current turn after context updates are persisted.
    ///
    /// When this is `None`, settings diffing treats the next turn as having no
    /// baseline and emits a full reinjection of context state. Rollback may
    /// also clear this when it trims a mixed initial-context developer bundle
    /// whose non-diff fragments no longer exist in the surviving history.
    realized_context_baseline: RealizedContextBaseline,
    /// World state most recently appended to model-visible history.
    world_state_baseline: Option<Arc<WorldStateSnapshot>>,
    /// Ranges admitted from completed model streams in this canonical history.
    completed_reasoning_generations: Arc<VecDeque<ReasoningGenerationItem>>,
    reasoning_estimates: ReasoningEstimates,
    /// When `pressure_reasoning_retirement` is enabled, sampling prompts leave out
    /// reasoning older than the generations the latest context-pressure
    /// retirement kept. Stored history keeps every item.
    pressure_reasoning_retirement: bool,
}

impl ContextManager {
    pub fn new() -> Self {
        Self {
            items: Arc::new(Vec::new()),
            history_version: 0,
            projection_revision: 0,
            tool_history: Arc::new(ToolHistoryState::default()),
            tool_call_classes: Default::default(),
            prepared_history: Arc::new(StdMutex::new(None)),
            hypothetical_sampling_estimate: Arc::new(StdMutex::new(None)),
            sampling_projection_anchor: Arc::new(StdMutex::new(None)),
            item_token_estimates: Arc::new(StdMutex::new(HashMap::new())),
            tool_result_token_counts: Default::default(),
            token_info: TokenUsageInfo::new_or_append(
                &None, &None, /*model_context_window*/ None,
            ),
            forced_context_floor: None,
            acknowledged_model_end: None,
            realized_context_baseline: RealizedContextBaseline::Unknown,
            world_state_baseline: None,
            completed_reasoning_generations: Arc::default(),
            reasoning_estimates: ReasoningEstimates::default(),
            pressure_reasoning_retirement: false,
        }
    }

    pub fn set_pressure_reasoning_retirement(&mut self, enabled: bool) {
        self.pressure_reasoning_retirement = enabled;
    }

    pub fn token_info(&self) -> Option<TokenUsageInfo> {
        let mut info = self.token_info.clone()?;
        if let Some(floor) = self.forced_context_floor {
            info.estimated_context_tokens = Some(info.context_tokens().max(floor));
        }
        Some(info)
    }

    pub fn set_token_info(&mut self, info: Option<TokenUsageInfo>) {
        self.token_info = info;
    }

    pub fn set_reference_context_item(&mut self, item: Option<TurnContextItem>) {
        self.realized_context_baseline = item.map_or(RealizedContextBaseline::Unknown, |item| {
            RealizedContextBaseline::Known(Arc::new(item))
        });
    }

    pub fn reference_context_item(&self) -> Option<TurnContextItem> {
        match &self.realized_context_baseline {
            RealizedContextBaseline::Known(item) => Some(item.as_ref().clone()),
            RealizedContextBaseline::Unknown => None,
        }
    }

    pub fn has_reference_context_item(&self) -> bool {
        matches!(
            self.realized_context_baseline,
            RealizedContextBaseline::Known(_)
        )
    }

    pub fn update_world_state(
        &mut self,
        world_state: &WorldState,
    ) -> (Vec<Box<dyn ContextualUserFragment>>, Option<WorldStateItem>) {
        let (fragments, snapshot) = world_state
            .render_history_diff_with_snapshot(self.world_state_baseline.as_deref(), &self.items);
        let rollout_item = self.world_state_baseline.as_ref().map_or_else(
            || Some(WorldStateItem::full(snapshot.clone().into_value())),
            |previous| {
                snapshot
                    .merge_patch_from(previous.as_ref())
                    .map(WorldStateItem::patch)
            },
        );
        self.world_state_baseline = Some(Arc::new(snapshot));
        (fragments, rollout_item)
    }

    pub fn set_world_state_baseline(&mut self, snapshot: WorldStateSnapshot) {
        self.world_state_baseline = Some(Arc::new(snapshot));
    }

    pub fn world_state_baseline(&self) -> Option<WorldStateSnapshot> {
        self.world_state_baseline
            .as_ref()
            .map(|snapshot| snapshot.as_ref().clone())
    }


    pub fn mark_realized_context_unknown(&mut self) {
        self.realized_context_baseline = RealizedContextBaseline::Unknown;
        self.world_state_baseline = None;
    }

    pub fn set_token_usage_full(&mut self, context_window: i64) {
        let context_window = self.forced_context_floor.unwrap_or(0).max(context_window);
        self.forced_context_floor = Some(context_window);
        match &mut self.token_info {
            Some(info) => info.fill_to_context_window(context_window),
            None => {
                self.token_info = Some(TokenUsageInfo::full_context_window(context_window));
            }
        }
    }

    /// Apply a measured retirement reduction without erasing independent usage receipts.
    pub fn discount_retired_context_tokens(&mut self, retired_tokens: i64) {
        let Some(mut info) = self.token_info() else {
            return;
        };
        let reduce = |tokens: i64| tokens.saturating_sub(retired_tokens.max(0)).max(0);
        self.forced_context_floor = self.forced_context_floor.map(reduce);
        info.estimated_context_tokens = Some(reduce(info.context_tokens()));
        self.token_info = Some(info);
    }

    pub fn set_tool_history_state(&mut self, state: ToolHistoryState) {
        self.tool_history = Arc::new(state);
        self.clear_sampling_projection_anchor();
    }

    pub fn tool_history_state(&self) -> ToolHistoryState {
        (*self.tool_history).clone()
    }

    pub fn tool_history_state_ref(&self) -> &ToolHistoryState {
        &self.tool_history
    }

    pub fn sampling_replay_snapshot(&self) -> SamplingReplaySnapshot {
        SamplingReplaySnapshot {
            canonical_history: Arc::clone(&self.items),
            tool_history_state: Arc::clone(&self.tool_history),
            reasoning_estimates: self.reasoning_estimates.clone(),
        }
    }

    pub fn read_status_page(
        &self,
        paths: &[std::path::PathBuf],
        environment_id: Option<&str>,
        query: &crate::tool_history::ReadStatusQuery,
    ) -> serde_json::Value {
        self.tool_history
            .read_status_page(paths, environment_id, self.raw_items(), query)
    }




    pub fn apply_tool_history_mutation(
        &mut self,
        mutation: &crate::tool_history::ToolHistoryMutation,
    ) -> bool {
        // Every tool-history mutation affects the projection applied after
        // canonical preparation. Re-run that projection against current state
        // while preserving the normalized history and its token estimates.
        mutation.apply(Arc::make_mut(&mut self.tool_history))
    }

    pub fn mark_tool_history_consumed_with_delta(
        &mut self,
        input: &[ResponseItem],
        provider_history: &[ResponseItem],
        generation: ModelGenerationId,
    ) -> (
        std::collections::BTreeSet<String>,
        std::collections::BTreeMap<String, crate::tool_history::RetiredFailurePin>,
    ) {
        let pins = self.tool_history.delivered_retired_failure_pins(input, provider_history, self.raw_items());
        let tool_history = Arc::make_mut(&mut self.tool_history);
        tool_history.record_retired_failure_pins(&pins);
        (tool_history.mark_consumed_with_delta(input, generation), pins)
    }

    /// Returns raw items in the history.
    /// Identity of destructive history changes, independent of append-only growth.
    pub fn history_version(&self) -> u64 {
        self.history_version
    }

    pub fn sampling_history_extent(&self) -> SamplingHistoryExtent {
        SamplingHistoryExtent {
            history_version: self.history_version,
            item_count: self.items.len(),
        }
    }

    pub fn raw_items(&self) -> &[ResponseItem] {
        &self.items
    }

    /// Returns raw items in the history and consumes the snapshot.
    pub fn into_raw_items(self) -> Vec<ResponseItem> {
        Arc::unwrap_or_clone(self.items)
    }

    /// Returns the immutable raw-item snapshot without cloning its contents.
    pub fn into_shared_raw_items(self) -> Arc<Vec<ResponseItem>> {
        self.items
    }


    pub fn reserved_tool_call_ids(&self) -> std::collections::HashSet<String> {
        let mut ids = self.tool_history.reserved_call_ids();
        // Historical shell calls can own their item ID even without a result.
        // Reserve that key before routing a new call with a reused provider ID.
        ids.extend(
            self.items
                .iter()
                .filter_map(crate::tool_occurrence::history_identity)
                .map(|(_, _, id)| id.to_string()),
        );
        ids
    }

    pub fn replace(&mut self, mut items: Vec<ResponseItem>) {
        items.retain(is_api_message);
        Arc::make_mut(&mut self.tool_history).retain_for_history(&items);
        self.reasoning_estimates.retain_history(&items);
        self.items = Arc::new(items);
        // Existing receipts describe the input before this replacement.
        self.forced_context_floor = None;
        self.acknowledged_model_end = None;
        self.completed_reasoning_generations = Arc::default();
        self.history_version = self.history_version.saturating_add(1);
        self.invalidate_prepared_history();
        self.world_state_baseline = None;
        self.realized_context_baseline = RealizedContextBaseline::Unknown;
    }

    /// Drop the last `num_turns` instruction turns from this history.
    ///
    /// Instruction turns are history messages that should behave like a new prompt boundary:
    /// ordinary user messages and structured assistant inter-agent instructions.
    ///
    /// This mirrors thread-rollback semantics:
    /// - `num_turns == 0` is a no-op
    /// - if there are no user turns, this is a no-op
    /// - if `num_turns` exceeds the number of user turns, all user turns are dropped while
    ///   preserving any items that occurred before the first user message.
    ///
    /// If rollback trims a pre-turn developer message that mixes contextual fragments with
    /// persistent developer text from `build_initial_context`, this also clears
    /// `reference_context_item`. The surviving history no longer contains the full bundle that
    /// established the prior baseline, so future turns must fall back to full reinjection instead
    /// of diffing against stale state.
    pub fn drop_last_n_user_turns(&mut self, num_turns: u32) {
        if num_turns == 0 {
            return;
        }

        let snapshot = self.items.clone();
        let user_positions = user_message_positions(&snapshot);
        let Some(&first_instruction_turn_idx) = user_positions.first() else {
            return;
        };

        let n_from_end = usize::try_from(num_turns).unwrap_or(usize::MAX);
        let mut cut_idx = if n_from_end >= user_positions.len() {
            first_instruction_turn_idx
        } else {
            user_positions[user_positions.len() - n_from_end]
        };

        cut_idx =
            self.trim_pre_turn_context_updates(&snapshot, first_instruction_turn_idx, cut_idx);

        let surviving_generations = self.reasoning_generations();
        self.replace(snapshot[..cut_idx].to_vec());
        for generation in surviving_generations {
            self.note_reasoning_generation(generation);
        }
    }

    /// Walk backward from a rollback cut and trim contiguous pre-turn context-update items.
    ///
    /// Returns the adjusted cut index after removing contextual developer/user items immediately
    /// above the rolled-back turn boundary.
    ///
    /// `first_instruction_turn_idx` is the earliest rollback-eligible instruction-turn boundary
    /// in `snapshot`; the trim walk never crosses it so any session-prefix items that predate the
    /// first real turn survive rollback.
    ///
    /// `cut_idx` is the tentative slice boundary after dropping the requested number of
    /// instruction turns, before stripping contextual pre-turn items that sit immediately above
    /// that boundary.
    ///
    /// If any trimmed developer message was a mixed `build_initial_context` bundle containing both
    /// rollback-trimmable contextual fragments and persistent developer text, this also clears the
    /// stored `reference_context_item` baseline so the next real turn falls back to full
    /// reinjection.
    fn trim_pre_turn_context_updates(
        &mut self,
        snapshot: &[ResponseItem],
        first_instruction_turn_idx: usize,
        mut cut_idx: usize,
    ) -> usize {
        while cut_idx > first_instruction_turn_idx {
            match &snapshot[cut_idx - 1] {
                ResponseItem::Message { role, content, .. }
                    if role == "developer" && is_contextual_dev_message_content(content) =>
                {
                    if has_non_contextual_dev_message_content(content) {
                        // Mixed `build_initial_context` bundles are not reconstructible from
                        // steady-state diffs once trimmed, so the next real turn must fully
                        // reinject context instead of diffing against a stale baseline.
                        self.realized_context_baseline = RealizedContextBaseline::Unknown;
                    }
                    cut_idx -= 1;
                }
                item if is_contextual_user_message(item) => {
                    cut_idx -= 1;
                }
                _ => break,
            }
        }
        cut_idx
    }

    fn invalidate_prepared_history(&mut self) {
        self.projection_revision = self.projection_revision.saturating_add(1);
        // Prompt preparation may still be using a cloned history snapshot. Detach
        // this revision's caches instead of waiting for that snapshot's cache locks
        // while a tool dispatch holds the session state lock.
        self.prepared_history = Arc::new(StdMutex::new(None));
        self.hypothetical_sampling_estimate = Default::default();
        self.item_token_estimates = Arc::new(StdMutex::new(HashMap::new()));
        self.tool_result_token_counts = Default::default();
        self.clear_sampling_projection_anchor();
    }
}

fn weak_ptr_eq_arc<T>(weak: &Weak<T>, strong: &Arc<T>) -> bool {
    std::ptr::eq(weak.as_ptr(), Arc::as_ptr(strong))
}

/// API messages include every non-system item (user/assistant messages, reasoning,
/// tool calls, tool outputs, shell calls, web-search calls, and image-generation
/// calls).
fn is_api_message(message: &ResponseItem) -> bool {
    match message {
        // Rollouts keep their original bytes; do not re-inject retired advice
        // when reconstructing model context from an older rollout.
        ResponseItem::Message { role, content, .. }
            if role == "developer"
                && matches!(content.as_slice(), [ContentItem::InputText { text }]
                    if text.starts_with("<evidence_memory_advisory id=\"")) => false,
        ResponseItem::Message { role, .. } => {
            role.as_str() != "system"
                || crate::stable_context::is_trusted_selected_skill_item(message)
        }
        ResponseItem::AdditionalTools { .. }
        | ResponseItem::AgentMessage { .. }
        | ResponseItem::FunctionCallOutput { .. }
        | ResponseItem::FunctionCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::ToolSearchOutput { .. }
        | ResponseItem::CustomToolCall { .. }
        | ResponseItem::CustomToolCallOutput { .. }
        | ResponseItem::Reasoning { .. }
        | ResponseItem::ImageGenerationCall { .. }
        | ResponseItem::Compaction { .. }
        | ResponseItem::ConfigurationUpdate { .. } => true,
        ResponseItem::CompactionTrigger { .. } => false,
        ResponseItem::Other => false,
    }
}

/// End of a task established by authoritative terminal evidence, if available.
/// A final-channel answer or a later user request does not establish completion.
pub fn completed_turn_boundary(_items: &[ResponseItem]) -> Option<usize> {
    // ResponseItem carries presentation and checklist state, not an accepted
    // task-completion receipt. Fail open rather than interpreting prose (or
    // unchecked boxes) as terminal evidence. Explicit turn-scoped advice still
    // expires by its owning turn; normal bounded compaction remains available.
    None
}

pub fn is_user_turn_boundary(item: &ResponseItem) -> bool {
    codex_context_fragments::is_user_turn_boundary(item)
}

fn user_message_positions(items: &[ResponseItem]) -> Vec<usize> {
    let mut positions = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        if is_user_turn_boundary(item) {
            positions.push(idx);
        }
    }
    positions
}

