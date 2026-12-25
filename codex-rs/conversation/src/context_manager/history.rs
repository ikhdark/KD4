//! The canonical transcript and its version: raw items, the tool-history ledger handle, replacement and cache invalidation.

mod compaction;
mod context_baseline;
mod plan_receipt_projection;
mod preparation;
mod prepared_cache;
mod prepared_prompt;
mod reasoning_estimates;
mod recording;
mod restored_images;
mod retirement;
mod sampling_continuation;
mod token_accounting;
mod tool_call_class;

pub use recording::truncate_function_output_payload;
pub use retirement::CONTEXT_PRESSURE_KEPT_GENERATIONS;

use crate::context_manager::history::sampling_continuation::SamplingProjectionCacheEntry;
pub use crate::context_manager::history::restored_images::restored_user_image_projection;
use reasoning_estimates::ReasoningEstimates;
use crate::context_manager::history::tool_call_class::ToolCallClassificationIndex;
use crate::context::world_state::WorldStateSnapshot;
use crate::tool_history::ModelGenerationId;
use crate::tool_history::ToolHistoryState;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ReasoningGenerationItem;
use codex_protocol::protocol::TokenUsageInfo;
use serde::Serialize;
use std::collections::VecDeque;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::Weak;
pub use prepared_cache::PreparedHistoryPolicy;
pub use prepared_prompt::PreparedPromptInput;
use context_baseline::RealizedContextBaseline;
use prepared_cache::PreparedAppendSource;
use prepared_cache::PreparedHistoryCacheEntry;
use prepared_cache::PreparedHistoryProjection;
use token_accounting::HypotheticalSamplingEstimate;
use token_accounting::ItemTokenEstimateCacheNamespace;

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

/// Canonical history position at sampling preparation, before projection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SamplingHistoryExtent {
    history_version: u64,
    item_count: usize,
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
        ResponseItem::Message { role, .. } => {
            role.as_str() != "system"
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
