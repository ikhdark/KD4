use crate::context::ContextualUserFragment;
use crate::context::PromptProvenanceSidecar;
use crate::context::mcp_catalog_notice::project_mcp_catalog_notices;
use crate::context::world_state::WorldState;
use crate::context::world_state::WorldStateSnapshot;
use crate::context_manager::normalize;
use crate::event_mapping::has_non_contextual_dev_message_content;
use crate::event_mapping::is_contextual_dev_message_content;
use crate::event_mapping::is_contextual_user_message;
use crate::workspace::WorkspaceEvidenceIdentity;
use crate::stable_context::StableContextManifest;
use crate::stable_context::StableContextTarget;
use crate::stable_context::project_stable_context;
use crate::tool_history::ModelGenerationId;
use crate::tool_history::SamplingProjectionAnchor;
use crate::tool_history::ToolHistoryProjection;
use crate::tool_history::ToolHistoryState;
use crate::tool_history::ToolHistorySubstitution;
use crate::tool_history::item_call_id;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::InputModality;
use codex_protocol::protocol::ReasoningGenerationItem;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TokenUsageInfo;
use codex_protocol::protocol::TurnContextItem;
use codex_protocol::protocol::WorldStateItem;
use codex_utils_cache::BlockingLruCache;
use codex_utils_image::MAX_PROMPT_IMAGE_SOURCE_BYTES;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_output_truncation::approx_bytes_for_tokens;
use codex_utils_output_truncation::approx_token_count;
use codex_utils_output_truncation::approx_tokens_from_byte_count_i64;
use codex_utils_output_truncation::truncate_function_output_items_with_policy;
use codex_utils_output_truncation::truncate_text;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::collections::HashMap;
use std::collections::HashSet;
use std::io::Write;
use std::num::NonZeroUsize;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::sync::Weak;

const PREPARED_HISTORY_POLICY_VERSION: u16 = 8;
const PREPARED_HISTORY_HASH_DOMAIN: &[u8] = b"codex.pending-turn.prepared-history.v8";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreparedHistoryPolicy {
    version: u16,
    supports_images: bool,
    stable_context_target: StableContextTarget,
    pressure_reasoning_retirement: bool,
}

/// Newest generations whose reasoning a context-pressure retirement keeps in
/// the sampling projection; matches proactive retirement's inline outputs
/// (`CONTEXT_PRESSURE_KEPT_GENERATIONS`). Failed-summary retirement keeps fewer
/// outputs inline but writes the same checkpoint, so it keeps this window too.
const PRESSURE_RETIREMENT_KEPT_REASONING_GENERATIONS: usize = 3;
const MAX_REASONING_RECEIPTS_PER_CHECKPOINT: usize = 128;

#[derive(Debug)]
struct PreparedPromptItemsAppend {
    prefix: PreparedPromptItems,
    suffix: Arc<[ResponseItem]>,
}

#[derive(Debug)]
struct PreparedPromptItemsInner {
    // This node relinquishes the chunks after creating its flat array.
    source: StdMutex<Option<PreparedPromptItemsAppend>>,
    len: usize,
    flattened: OnceLock<Arc<[ResponseItem]>>,
}

/// Persistent prompt items. Safe history appends add one shared suffix instead
/// of copying every prepared projection's full prefix. A projection is flattened
/// once, on demand, when a transport-facing caller asks for a shared slice.
#[derive(Clone, Debug)]
struct PreparedPromptItems(Arc<PreparedPromptItemsInner>);

impl PreparedPromptItems {
    fn from_shared(items: Arc<[ResponseItem]>) -> Self {
        Self(Arc::new(PreparedPromptItemsInner {
            len: items.len(),
            source: StdMutex::new(None),
            flattened: OnceLock::from(items),
        }))
    }

    fn appended(&self, suffix: Arc<[ResponseItem]>) -> Self {
        if suffix.is_empty() {
            return self.clone();
        }
        Self(Arc::new(PreparedPromptItemsInner {
            len: self.0.len.saturating_add(suffix.len()),
            source: StdMutex::new(Some(PreparedPromptItemsAppend {
                prefix: self.clone(),
                suffix,
            })),
            flattened: OnceLock::new(),
        }))
    }

    fn shared(&self) -> Arc<[ResponseItem]> {
        Arc::clone(self.flattened())
    }

    fn flattened(&self) -> &Arc<[ResponseItem]> {
        self.0.flattened.get_or_init(|| {
            let mut chunks = Vec::new();
            self.collect_prefix_chunks(self.0.len, &mut chunks);

            let mut flattened = Vec::with_capacity(self.0.len);
            for (chunk, len) in chunks {
                flattened.extend_from_slice(&chunk[..len]);
            }
            let flattened = flattened.into();
            // No fallible work remains before OnceLock publishes the array.
            // A traversal that sees the emptied slot waits for publication;
            // it never holds the source lock while visiting a prefix.
            self.0.source.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            flattened
        })
    }

    fn collect_prefix_chunks(&self, len: usize, chunks: &mut Vec<(Arc<[ResponseItem]>, usize)>) {
        let mut current = self.clone();
        let mut remaining = len.min(self.0.len);
        let mut reversed = Vec::new();
        while remaining > 0 {
            let next = {
                if let Some(items) = current.0.flattened.get() {
                    reversed.push((Arc::clone(items), remaining));
                    break;
                }
                let source = current.0.source.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(appended) = source.as_ref() else {
                    drop(source);
                    reversed.push((Arc::clone(current.0.flattened.wait()), remaining));
                    break;
                };
                let suffix_len = remaining.saturating_sub(appended.prefix.0.len);
                if suffix_len > 0 {
                    reversed.push((Arc::clone(&appended.suffix), suffix_len));
                }
                remaining = remaining.min(appended.prefix.0.len);
                appended.prefix.clone()
            };
            current = next;
        }
        chunks.extend(reversed.into_iter().rev());
    }

    fn as_slice(&self) -> &[ResponseItem] {
        self.flattened().as_ref()
    }

    fn shares_storage_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

}

pub type SharedPromptProjections = [Arc<[ResponseItem]>; 4];

/// Immutable preparation inputs for offline retirement/request reconstruction.
/// This sidecar never enters a provider prompt or mutates the live ledger.
#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub struct SamplingReplaySnapshot {
    pub canonical_history: Arc<Vec<ResponseItem>>,
    pub tool_history_state: Arc<ToolHistoryState>,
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
struct PreparedHistoryFingerprint {
    hasher: Sha256,
    digest: [u8; 32],
}

impl PreparedHistoryFingerprint {
    fn new(
        items: &[ResponseItem],
        manifest: &StableContextManifest,
        policy: PreparedHistoryPolicy,
    ) -> serde_json::Result<Self> {
        let mut hasher = Sha256::new();
        hasher.update(PREPARED_HISTORY_HASH_DOMAIN);
        hasher.update(policy.version.to_be_bytes());
        hasher.update([u8::from(policy.supports_images)]);
        hasher.update([match policy.stable_context_target {
            StableContextTarget::Sampling => 1,
            StableContextTarget::FailOpen => 0,
        }]);
        // Keep disabled-policy fingerprints compatible with pre-feature history.
        if policy.pressure_reasoning_retirement {
            hasher.update(b"pressure_reasoning_retirement");
        }
        hasher.update(manifest.fingerprint());
        hash_prepared_history_items(&mut hasher, items)?;
        let digest = hasher.clone().finalize().into();
        Ok(Self {
            hasher,
            digest,
        })
    }

    fn append(&self, items: &[ResponseItem]) -> serde_json::Result<Self> {
        let mut hasher = self.hasher.clone();
        hash_prepared_history_items(&mut hasher, items)?;
        let digest = hasher.clone().finalize().into();
        Ok(Self {
            hasher,
            digest,
        })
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

#[derive(Clone, Debug)]
struct LocalCompactionItemsCacheEntry {
    source_items: Weak<Vec<ResponseItem>>,
    projection_revision: u64,
    policy: PreparedHistoryPolicy,
    items: Arc<[ResponseItem]>,
}

/// Keep measurement state with the exact projection it describes. A verified
/// continuation can extend it without hashing or classifying the sent prefix.
#[derive(Clone, Debug)]
struct SamplingProjectionCacheEntry {
    anchor: SamplingProjectionAnchor,
    fingerprint: Option<PreparedHistoryFingerprint>,
    prompt_provenance: PromptProvenanceSidecar,
    stable_context_manifest: StableContextManifest,
    policy: PreparedHistoryPolicy,
}

impl SamplingProjectionCacheEntry {
    fn new(anchor: SamplingProjectionAnchor, prepared: &PreparedHistoryProjection) -> Self {
        Self {
            anchor,
            fingerprint: prepared.fingerprint.clone(),
            prompt_provenance: prepared.prompt_provenance.clone(),
            stable_context_manifest: prepared.stable_context_manifest.clone(),
            policy: prepared.policy,
        }
    }

    fn metadata_matches(&self, prepared: &PreparedHistoryProjection) -> bool {
        let previous = &self.stable_context_manifest;
        let current = &prepared.stable_context_manifest;
        self.policy == prepared.policy
            && previous.fingerprint() == current.fingerprint()
            && previous.projection_enabled() == current.projection_enabled()
            && previous.fail_open() == current.fail_open()
            // The fingerprint excludes DynamicHistory, but provenance reads
            // every component. Ignore only the measurement-only reuse marker.
            && previous.components().len() == current.components().len()
            && previous.components().iter().zip(current.components()).all(
                |(previous, current)| {
                    previous.kind == current.kind
                        && previous.identity == current.identity
                        && previous.active == current.active
                        && previous.disposition == current.disposition
                },
            )
    }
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

/// Occurrence-aware tool ownership without repeated history scans.
#[derive(Clone, Copy, Debug, Default)]
struct ToolCallClassification {
    exact_read: bool,
    code_mode_budget: bool,
}

#[derive(Clone, Debug, Default)]
struct ToolCallClassificationIndex {
    source: Weak<Vec<ResponseItem>>,
    // Function (including legacy shell) and custom occurrences are independent.
    // Ambiguous owners cannot confer exemptions, but still protect exact claims.
    pending: [HashMap<String, ToolCallClassification>; 2],
}

impl ToolCallClassificationIndex {
    fn refresh(&mut self, items: &Arc<Vec<ResponseItem>>) {
        if !weak_ptr_eq_arc(&self.source, items) {
            self.pending = Default::default();
            for item in items.iter() {
                self.observe(item);
            }
            self.source = Arc::downgrade(items);
        }
    }

    fn observe(&mut self, item: &ResponseItem) -> ToolCallClassification {
        let Some((kind, is_call, id)) = crate::tool_occurrence::history_identity(item) else {
            return ToolCallClassification::default();
        };
        let Some(pending) = self.pending.get_mut(usize::from(kind)) else {
            return ToolCallClassification::default();
        };
        if !is_call {
            return pending.remove(id).unwrap_or_default();
        }
        let class = match item {
            ResponseItem::FunctionCall { name, namespace: None, .. }
            | ResponseItem::CustomToolCall { name, namespace: None, .. } => ToolCallClassification {
                exact_read: matches!(name.as_str(), "read_file" | "read_tool_output"),
                code_mode_budget: matches!(name.as_str(), "exec" | "wait"),
            },
            _ => ToolCallClassification::default(),
        };
        pending.entry(id.to_owned()).and_modify(|old| {
            old.code_mode_budget = false;
            old.exact_read |= class.exact_read;
        }).or_insert(class);
        ToolCallClassification::default()
    }

    // Workspace-evidence preparation is a preview; only recording consumes
    // the occurrence, so recording the same item observes the same budget.
    fn output_class(&self, item: &ResponseItem) -> ToolCallClassification {
        let Some((kind, false, id)) = crate::tool_occurrence::history_identity(item) else {
            return ToolCallClassification::default();
        };
        self.pending.get(usize::from(kind))
            .and_then(|pending| pending.get(id))
            .copied()
            .unwrap_or_default()
    }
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
    local_compaction_items: Arc<StdMutex<Option<LocalCompactionItemsCacheEntry>>>,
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
            local_compaction_items: Arc::new(StdMutex::new(None)),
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

    /// `items` is ordered from oldest to newest.
    pub fn record_items<I>(&mut self, items: I, policy: TruncationPolicy)
    where
        I: IntoIterator,
        I::Item: std::ops::Deref<Target = ResponseItem>,
    {
        if Arc::strong_count(&self.tool_call_classes) > 1 {
            let index = self.tool_call_classes.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            self.tool_call_classes = Arc::new(StdMutex::new(index));
        }
        let index_slot = Arc::get_mut(&mut self.tool_call_classes)
            .expect("classification index was detached before the append")
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Do not publish a partial index if the input iterator unwinds before
        // committing the batch. Apply the same ordering as separate appends.
        let mut index = std::mem::take(index_slot);
        index.refresh(&self.items);
        let appended = items
            .into_iter()
            .filter_map(|item| {
                let item = item.deref();
                if !is_api_message(item) {
                    return None;
                }
                let class = index.observe(item);
                Some(Self::process_classified_item(item, policy, class))
            })
            .collect::<Vec<_>>();
        if appended.is_empty() {
            *index_slot = index;
            return;
        }
        // User messages extend the same provider prefix. Only destructive
        // history changes (compaction, rollback, replacement) reset the anchor.
        // Clones may prepare the same snapshot together, but a divergent append
        // must not reuse another branch's positional estimates or consume its cache.
        if Arc::strong_count(&self.prepared_history) > 1 {
            let cache = self
                .prepared_history
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            self.prepared_history = Arc::new(StdMutex::new(cache));
        }
        if Arc::strong_count(&self.item_token_estimates) > 1 {
            let estimates = self
                .item_token_estimates
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            self.item_token_estimates = Arc::new(StdMutex::new(estimates));
        }
        let prepared_append = {
            let mut cache = self
                .prepared_history
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let source = cache.as_ref().filter(|entry| entry.append_safe).and_then(|entry| {
                if weak_ptr_eq_arc(&entry.source_items, &self.items) {
                    Some(PreparedAppendSource::Prepared)
                } else if entry
                    .pending_source_items
                    .as_ref()
                    .is_some_and(|source| weak_ptr_eq_arc(source, &self.items))
                {
                    Some(PreparedAppendSource::Pending)
                } else {
                    None
                }
            });
            source.and_then(|source| {
                cache.take().map(|mut entry| {
                    // `Arc::make_mut` dissociates weak pointers by moving the Arc
                    // allocation. Drop cache-owned identities first so a unique raw
                    // history allocation can be extended in place.
                    entry.source_items = Weak::new();
                    entry.pending_source_items = None;
                    (entry, source)
                })
            })
        };
        if let Some(cache) = Arc::get_mut(&mut self.hypothetical_sampling_estimate) {
            *cache.get_mut().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        } else {
            self.hypothetical_sampling_estimate = Default::default();
        }
        // The cache is keyed to a complete transcript, so it cannot extend
        // across appends. Leave older snapshots' slots alone.
        self.local_compaction_items = Default::default();
        index.source = Weak::new();
        // Two writable snapshots can append different items at the same raw
        // position. A reader can only contribute counts for the shared prefix.
        if Arc::strong_count(&self.items) > 1 {
            let counts = self.tool_result_token_counts.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            self.tool_result_token_counts = Arc::new(StdMutex::new(counts));
        }
        let append_start = self.items.len();
        Arc::make_mut(&mut self.items).extend(appended);
        index.source = Arc::downgrade(&self.items);
        *index_slot = index;
        let previous_revision = self.projection_revision;
        self.projection_revision = self.projection_revision.saturating_add(1);
        let preserved_policy = self.advance_prepared_history_for_append(
            append_start,
            previous_revision,
            prepared_append,
        );
        self.advance_item_token_estimates_for_append(
            previous_revision,
            preserved_policy,
        );
    }

    /// Returns the history prepared for sending to the model. This applies a proper
    /// normalization and drops un-suited items. A text-only projection replaces
    /// optional restored user images with notices; required images still reach
    /// modality admission unchanged.
    pub fn for_prompt(self, input_modalities: &[InputModality]) -> Vec<ResponseItem> {
        self.prepare_for_prompt(input_modalities).items().to_vec()
    }

    pub fn prepare_for_prompt(
        self,
        input_modalities: &[InputModality],
    ) -> PreparedPromptInput {
        self.prepare_for_prompt_target(input_modalities, StableContextTarget::FailOpen)
    }


    fn prepared_history_policy(
        &self,
        input_modalities: &[InputModality],
        stable_context_target: StableContextTarget,
    ) -> PreparedHistoryPolicy {
        PreparedHistoryPolicy {
            version: PREPARED_HISTORY_POLICY_VERSION,
            supports_images: input_modalities.contains(&InputModality::Image),
            stable_context_target,
            pressure_reasoning_retirement: self.pressure_reasoning_retirement
                && stable_context_target == StableContextTarget::Sampling,
        }
    }

    fn prepare_for_prompt_target(
        self,
        input_modalities: &[InputModality],
        stable_context_target: StableContextTarget,
    ) -> PreparedPromptInput {
        // Consumption/failure state can advance without changing prompt bytes.
        let history_extent = self.sampling_history_extent();
        let replay_snapshot = self.sampling_replay_snapshot();
        let policy = self.prepared_history_policy(input_modalities, stable_context_target);
        let projection = self.prepare_history_projection(policy);
        PreparedPromptInput {
            projection,
            replay_snapshot,
            history_extent,
        }
    }

    fn prepare_history_projection(
        mut self,
        policy: PreparedHistoryPolicy,
    ) -> PreparedHistoryProjection {
        let stable_context_target = policy.stable_context_target;
        let source_items = Arc::downgrade(&self.items);
        let prepared = self
            .prepared_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
            .filter(|entry| {
                weak_ptr_eq_arc(&entry.source_items, &self.items)
                    && entry.projection_revision == self.projection_revision
                    && entry.prepared.policy == policy
            })
            .map(|entry| {
                entry.prepared.stable_context_manifest = entry
                    .prepared
                    .stable_context_manifest
                    .with_local_reused(/*local_reused*/ true);
                entry.prepared.clone()
            });
        if let Some(projection) = prepared {
            if let Some(metrics) = codex_otel::global() {
                let _ = metrics.counter("codex.history.prepared_cache", 1, &[("result", "hit")]);
            }
            return projection;
        }
        if let Some(metrics) = codex_otel::global() {
            let _ = metrics.counter("codex.history.prepared_cache", 1, &[("result", "miss")]);
        }
        if policy.pressure_reasoning_retirement {
            // Check each proof against canonical positions before normalizing
            // or editing the sampling-only array. Legacy checkpoints have no
            // proof and never cause speculative reasoning eviction.
            let retired = retired_reasoning_indices(&self.items);
            if !retired.is_empty() {
                let mut index = 0;
                Arc::make_mut(&mut self.items).retain(|_| {
                    let keep = !retired.contains(&index);
                    index += 1;
                    keep
                });
            }
        }
        if stable_context_target != StableContextTarget::Sampling {
            evict_resolved_reasoning(Arc::make_mut(&mut self.items));
        }
        // Provider-held assistant calls and their outputs must remain verbatim
        // until an explicit reset. Compact plan history only for reset prompts.
        if stable_context_target != StableContextTarget::Sampling {
            project_update_plan_history(Arc::make_mut(&mut self.items));
        }
        let repaired_pairing = self.normalize_history();
        let mut normalized_items = Arc::unwrap_or_clone(self.items);
        let omitted_restored_user_images = !policy.supports_images
            && project_restored_user_images(&mut normalized_items);
        if stable_context_target == StableContextTarget::Sampling {
            append_turn_advice_expiry_notices(&mut normalized_items);
        } else {
            retire_expired_turn_advice(&mut normalized_items);
        }
        project_mcp_catalog_notices(
            &mut normalized_items,
            stable_context_target != StableContextTarget::Sampling,
        );
        let projection = if stable_context_target == StableContextTarget::Sampling {
            // Remove identical reinjections before latest-wins retirement. If
            // retirement runs first, it deletes the original prefix item even
            // when the new value is unchanged. Retain the first item (including
            // its identity and turn metadata); changed values still retire below.
            normalized_items =
                crate::stable_context::filter_unchanged_sampling_context_items(normalized_items);
            // Selected-skill injections follow the user item. Deduplicate
            // there on first presentation, not when a later user item moves
            // them into the prefix. Other updates stay in chronological order.
            if normalized_items.iter().rev().any(|item| {
                matches!(item, ResponseItem::Message { role, .. } if role == "user")
                    && is_user_turn_boundary(item)
                    && !crate::compact::is_compaction_summary_item(item)
                    && !crate::stable_context::is_trusted_stable_context_item(item)
            }) {
                crate::stable_context::project_sampling_history_with_receipt(normalized_items)
            } else {
                project_stable_context(normalized_items.into(), StableContextTarget::FailOpen)
            }
        } else {
            // Keep context updates at their original positions.
            project_stable_context(normalized_items.into(), StableContextTarget::FailOpen)
        };
        debug_assert_eq!(projection.items, projection.fallback_items);
        let items = projection.items;
        let mut prompt_provenance =
            PromptProvenanceSidecar::from_assembled_items(&items, &projection.manifest);
        prompt_provenance.set_tool_result_token_source(
            source_items.clone(), Arc::clone(&self.tool_result_token_counts),
        );
        let fingerprint =
            PreparedHistoryFingerprint::new(&items, &projection.manifest, policy).ok();
        let projected_items = items;
        let items = PreparedPromptItems::from_shared(Arc::clone(&projected_items));
        let fallback_items = items.clone();
        let prepared = PreparedHistoryProjection {
            unreplaced_items: items.clone(),
            unreplaced_fallback_items: fallback_items.clone(),
            items,
            fallback_items,
            tool_history_substitutions: Arc::from([]),
            fallback_tool_history_substitutions: Arc::from([]),
            stable_context_manifest: projection.manifest,
            prompt_provenance,
            fingerprint,
            omitted_restored_user_images,
            policy,
        };
        if prepared.fingerprint.is_some() {
            *self
                .prepared_history
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(PreparedHistoryCacheEntry {
                    source_items,
                    projection_revision: self.projection_revision,
                    prepared: prepared.clone(),
                    // An output in a later suffix can change how the raw
                    // unmatched calls pair. Rebuild rather than extend repairs.
                    append_safe: !repaired_pairing,
                    pending_source_items: None,
                    pending_append: None,
                });
        }
        prepared
    }

    pub fn prepare_for_sampling_prompt_with_completed_tool_projection(
        self,
        input_modalities: &[InputModality],
        target: StableContextTarget,
        workspace_identity: Option<&WorkspaceEvidenceIdentity>,
        git_workspace: &impl Sync,
    ) -> PreparedPromptInput {
        debug_assert_eq!(target, StableContextTarget::Sampling);
        self.prepare_for_prompt_with_completed_tool_projection_target(
            input_modalities,
            target,
            workspace_identity,
            git_workspace,
            true,
        )
    }

    pub fn requires_workspace_evidence_validation(&self) -> bool {
        self.tool_history
            .requires_workspace_evidence_validation(self.items.as_slice())
    }

    pub fn can_use_root_only_workspace_identity(&self) -> bool {
        self.tool_history
            .can_use_root_only_workspace_identity(self.items.as_slice())
    }

    pub fn prepare_for_sampling_prompt_with_workspace_freshness(
        self,
        input_modalities: &[InputModality],
        target: StableContextTarget,
        workspace_identity: Option<&WorkspaceEvidenceIdentity>,
        git_workspace: &impl Sync,
    ) -> PreparedPromptInput {
        debug_assert_eq!(target, StableContextTarget::Sampling);
        self.prepare_for_prompt_with_completed_tool_projection_target(
            input_modalities,
            target,
            workspace_identity,
            git_workspace,
            false,
        )
    }

    /// The local summarizer cannot recover artifacts. Keep acquired evidence
    /// in its request without substituting receipts.
    pub fn for_local_compaction_prompt(
        self,
        input_modalities: &[InputModality],
        workspace_identity: Option<&WorkspaceEvidenceIdentity>,
        git_workspace: &impl Sync,
    ) -> Arc<[ResponseItem]> {
        let tool_history = Arc::clone(&self.tool_history);
        let items = self.prepare_local_compaction_items(input_modalities);
        tool_history
            .project_workspace_freshness_with_cache(
                items,
                workspace_identity,
                git_workspace,
            )
            .items
    }

    /// Local summarizer input with phase-checkpoint pins applied, as sampling
    /// and the compaction trigger measured it. Only for an exact input that
    /// cannot fit the model window: retired outputs stay exactly recoverable
    /// through their pins and the compaction source archive.
    pub fn for_local_compaction_prompt_with_checkpoint_pins(
        self,
        input_modalities: &[InputModality],
        workspace_identity: Option<&WorkspaceEvidenceIdentity>,
        git_workspace: &impl Sync,
    ) -> Arc<[ResponseItem]> {
        let tool_history = Arc::clone(&self.tool_history);
        let items = self.prepare_local_compaction_items(input_modalities);
        tool_history
            .project_sampling_with_workspace_cache(
                items,
                workspace_identity,
                git_workspace,
            )
            .items
    }

    fn prepare_local_compaction_items(mut self, input_modalities: &[InputModality]) -> Arc<[ResponseItem]> {
        let policy = PreparedHistoryPolicy {
            version: PREPARED_HISTORY_POLICY_VERSION,
            supports_images: input_modalities.contains(&InputModality::Image),
            stable_context_target: StableContextTarget::FailOpen,
            pressure_reasoning_retirement: false,
        };
        let source_items = Arc::downgrade(&self.items);
        if let Some(items) = self.local_compaction_items.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).as_ref()
            .filter(|entry| weak_ptr_eq_arc(&entry.source_items, &self.items)
                && entry.projection_revision == self.projection_revision && entry.policy == policy)
            .map(|entry| Arc::clone(&entry.items))
        {
            return items;
        }
        // Exactly the FailOpen normalization used by generic preparation.
        // FailOpen stable-context projection leaves these items unchanged;
        // its manifest, provenance and fingerprint are not local-model input.
        evict_resolved_reasoning(Arc::make_mut(&mut self.items));
        project_update_plan_history(Arc::make_mut(&mut self.items));
        self.normalize_history();
        let mut items = Arc::unwrap_or_clone(self.items);
        retire_expired_turn_advice(&mut items);
        project_mcp_catalog_notices(&mut items, /*reset*/ true);
        if !policy.supports_images {
            project_restored_user_images(&mut items);
        }
        let items: Arc<[ResponseItem]> = items.into();
        *self.local_compaction_items.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(LocalCompactionItemsCacheEntry {
                source_items, projection_revision: self.projection_revision, policy, items: Arc::clone(&items),
            });
        items
    }

    fn prepare_for_prompt_with_completed_tool_projection_target(
        self,
        input_modalities: &[InputModality],
        target: StableContextTarget,
        workspace_identity: Option<&WorkspaceEvidenceIdentity>,
        git_workspace: &impl Sync,
        completed_tool_projection: bool,
    ) -> PreparedPromptInput {
        let tool_history = Arc::clone(&self.tool_history);
        // Only sampling requests anchor on the previous request's projection.
        let anchor_slot = (target == StableContextTarget::Sampling)
            .then(|| Arc::clone(&self.sampling_projection_anchor));
        let prepared = self.prepare_for_prompt_target(input_modalities, target);
        let items = prepared.shared_items();
        let fallback_items = prepared.shared_fallback_items();
        let shares_input = Arc::ptr_eq(&items, &fallback_items);
        if let (Some(anchor_slot), true) = (anchor_slot.as_ref(), shares_input) {
            let anchor = anchor_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(projection) = anchor.as_ref().and_then(|anchor| {
                tool_history.project_continuation_with_workspace_cache(
                    &anchor.anchor,
                    Arc::clone(&items),
                    workspace_identity,
                    git_workspace,
                )
            }) {
                tracing::debug!(target: "codex_core::context_manager::history",
                    tool_history_projection_policy = "stable_sampling_continuation",
                    "selected provider-bound tool history projection"
                );
                let prepared = apply_tool_history_projection(
                    prepared,
                    projection.clone(),
                    projection.clone(),
                    anchor.as_ref(),
                );
                *anchor_slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(SamplingProjectionCacheEntry::new(
                        SamplingProjectionAnchor {
                            prepared_items: items,
                            projection,
                        },
                        &prepared.projection,
                    ));
                return prepared;
            }
        }
        let project = |items: Arc<[ResponseItem]>| {
            if completed_tool_projection || ToolHistoryState::has_phase_checkpoint(&items) {
                tracing::debug!(target: "codex_core::context_manager::history",
                    tool_history_projection_policy = "sampling_checkpoints_and_freshness",
                    "selected provider-bound tool history projection"
                );
                tool_history.project_sampling_with_workspace_cache(
                    items,
                    workspace_identity,
                    git_workspace,
                )
            } else {
                tracing::debug!(target: "codex_core::context_manager::history",
                    tool_history_projection_policy = "workspace_freshness_only",
                    "selected provider-bound tool history projection"
                );
                tool_history.project_workspace_freshness_with_cache(
                    items,
                    workspace_identity,
                    git_workspace,
                )
            }
        };
        let projection = project(Arc::clone(&items));
        // Most prompts have identical sampling and fallback input. Reuse this
        // request's projection, including its substitutions;
        // a distinct fallback must still be projected independently.
        let fallback_projection = if shares_input {
            projection.clone()
        } else {
            project(fallback_items)
        };
        let prepared =
            apply_tool_history_projection(prepared, projection.clone(), fallback_projection, None);
        if let Some(anchor_slot) = anchor_slot
            && shares_input
        {
            *anchor_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(SamplingProjectionCacheEntry::new(
                    SamplingProjectionAnchor {
                        prepared_items: items,
                        projection,
                    },
                    &prepared.projection,
                ));
        }
        prepared
    }

    fn clear_sampling_projection_anchor(&mut self) {
        // Detach rather than clear in place: a snapshot that is still preparing
        // a prompt may publish into the old slot, and that stale anchor must not
        // prefix the next request.
        self.sampling_projection_anchor = Arc::new(StdMutex::new(None));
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

    /// Whether a prepared retirement still describes this live history and ledger.
    pub fn matches_retirement_source(&self, source: &Self) -> bool {
        self.history_version == source.history_version
            && self.projection_revision == source.projection_revision
            && self.pressure_reasoning_retirement == source.pressure_reasoning_retirement
            && Arc::ptr_eq(&self.items, &source.items)
            && Arc::ptr_eq(&self.tool_history, &source.tool_history)
            && Arc::ptr_eq(&self.completed_reasoning_generations, &source.completed_reasoning_generations)
            && self.token_info == source.token_info
            && self.acknowledged_model_end == source.acknowledged_model_end
            && self.forced_context_floor == source.forced_context_floor
    }

    /// Prepare evidence only after all required output items have committed.
    /// A stale extent cannot bind provider reasoning across a history rewrite.
    pub fn completed_reasoning_generation(
        &self,
        generation: &ModelGenerationId,
        sent: SamplingHistoryExtent,
    ) -> Option<ReasoningGenerationItem> {
        if sent.history_version != self.history_version {
            return None;
        }
        let record = ReasoningGenerationItem {
            turn_id: generation.turn_id.clone(),
            generation: generation.ordinal,
            start: sent.item_count,
            end: self.items.len(),
            reasoning_sha256: reasoning_span_digest(&self.items, sent.item_count, self.items.len())?,
        };
        self.can_add_reasoning_generation(&record).then_some(record)
    }

    fn can_add_reasoning_generation(&self, record: &ReasoningGenerationItem) -> bool {
        let generations = &self.completed_reasoning_generations;
        !record.turn_id.is_empty()
            && generations.back().is_none_or(|last| record.start >= last.end)
            && !generations.iter().rev().take_while(|last| last.turn_id == record.turn_id)
                .any(|last| last.generation >= record.generation)
    }

    pub fn note_reasoning_generation(&mut self, record: ReasoningGenerationItem) -> bool {
        if !self.can_add_reasoning_generation(&record)
            || reasoning_span_digest(&self.items, record.start, record.end).as_deref()
                != Some(record.reasoning_sha256.as_str())
        {
            return false;
        }
        let generations = Arc::make_mut(&mut self.completed_reasoning_generations);
        generations.push_back(record);
        // Empty spans still count toward the working set, but do not need to
        // survive after they age out of it. Nonempty spans are bounded by history.
        let old = generations.len().saturating_sub(PRESSURE_RETIREMENT_KEPT_REASONING_GENERATIONS);
        if old > 0 && let Some(index) = generations.iter().take(old).position(|entry| entry.start == entry.end) {
            generations.remove(index);
        }
        true
    }

    pub fn reasoning_generations(&self) -> Vec<ReasoningGenerationItem> {
        self.completed_reasoning_generations.iter().cloned().collect()
    }

    /// Add position- and content-bound retirement receipts to the existing
    /// checkpoint evidence. Do not emit new receipts for unqualified history.
    pub fn reasoning_retirement_evidence(&self, mut lifecycle: serde_json::Value) -> serde_json::Value {
        if !self.pressure_reasoning_retirement {
            return lifecycle;
        }
        let eligible = self.completed_reasoning_generations.len()
            .saturating_sub(PRESSURE_RETIREMENT_KEPT_REASONING_GENERATIONS);
        if eligible == 0 {
            return lifecycle;
        }
        let already_retired = retired_reasoning_indices(&self.items);
        let receipts = self.completed_reasoning_generations.iter().take(eligible)
            .flat_map(|entry| entry.start..entry.end)
            .filter(|index| !already_retired.contains(index))
            .filter_map(|index| {
                let fingerprint = reasoning_fingerprint(self.items.get(index)?)?;
                Some((index, fingerprint))
            })
            .take(MAX_REASONING_RECEIPTS_PER_CHECKPOINT)
            .collect::<Vec<_>>();
        if !receipts.is_empty() {
            if lifecycle.is_null() {
                lifecycle = serde_json::Value::Object(Default::default());
            }
            if let Some(lifecycle) = lifecycle.as_object_mut() {
                lifecycle.insert("retired_reasoning".into(), serde_json::json!(receipts));
            }
        }
        lifecycle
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
        // project_continuation_with_workspace_cache); estimate that prompt,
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

    /// See [`ToolHistoryState::pressure_retirement_selection`].
    pub fn pressure_retirement_selection(
        &self,
        keep_generations: usize,
        target_tokens: u64,
    ) -> (Vec<String>, u64) {
        self.tool_history.pressure_retirement_selection(
            self.items.as_slice(),
            keep_generations,
            target_tokens,
        )
    }

    pub fn pressure_retirement_decision(
        &self,
        keep_generations: usize,
        target_tokens: u64,
    ) -> (Vec<String>, u64, serde_json::Value) {
        self.tool_history.pressure_retirement_decision(
            self.items.as_slice(), keep_generations, target_tokens, true,
        )
    }

    /// Propose one later cut within the original batch size, preserving the oldest-first default.
    pub fn pressure_retirement_later_cut(
        &self,
        keep_generations: usize,
        target_tokens: u64,
        first_call: &str,
        max_calls: usize,
    ) -> (Vec<String>, u64, serde_json::Value) {
        self.tool_history.pressure_retirement_decision_excluding(
            self.items.as_slice(), keep_generations, target_tokens, true, Some(first_call), max_calls,
        )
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
            let tokens = estimate_item_token_count(item) as u64;
            total = total.saturating_add(tokens);
            if index >= shared {
                suffix = suffix.saturating_add(tokens);
            }
        }
        (shared, total, suffix)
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
                        introduced_tokens.saturating_add(estimate_item_token_count(item));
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
        for (index, item) in items {
            if let Some(estimate) = cached.and_then(|cached| cached.get(&index)) {
                total = total.saturating_add(*estimate);
            } else {
                missing.push((index, item));
            }
        }
        drop(estimates);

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

    pub fn replace(&mut self, mut items: Vec<ResponseItem>) {
        items.retain(is_api_message);
        Arc::make_mut(&mut self.tool_history).retain_for_history(&items);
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
        }
    }

    fn acknowledged_sampling_end(&self, sent: SamplingHistoryExtent) -> Option<usize> {
        if sent.history_version != self.history_version {
            return None;
        }
        let appended = self.items.get(sent.item_count..)?;
        let response_end = appended
            .iter()
            .take_while(|item| is_model_generated_item(item))
            .count();
        // If locally injected items interleave with the response, no single
        // prefix describes the receipt. Use the complete local projection.
        if appended[response_end..].iter().any(is_model_generated_item) {
            return None;
        }
        Some(sent.item_count + response_end)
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
            .map(estimate_item_token_count)
            .fold(0i64, i64::saturating_add)
    }

    /// This function enforces a couple of invariants on the in-memory history:
    /// 1. every call (function/custom) has a corresponding output entry
    /// 2. every output has a corresponding call entry
    ///
    /// Image evidence is preserved; model compatibility is a request-admission decision.
    fn normalize_history(&mut self) -> bool {
        let items = Arc::make_mut(&mut self.items);
        // Host decision records are provenance, not developer instructions or
        // another user turn. Keep them only in raw/persisted history.
        items.retain(|item| !crate::user_decision::AcceptedUserDecision::is_native_snapshot(item));

        normalize::normalize_tool_history(items)

    }

    pub fn process_item(
        &self,
        item: &ResponseItem,
        policy: TruncationPolicy,
    ) -> ResponseItem {
        let class = if is_classified_tool_output(item) {
            let mut index = self.tool_call_classes.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            index.refresh(&self.items);
            index.output_class(item)
        } else {
            ToolCallClassification::default()
        };
        Self::process_classified_item(item, policy, class)
    }

    fn process_classified_item(
        item: &ResponseItem,
        policy: TruncationPolicy,
        class: ToolCallClassification,
    ) -> ResponseItem {
        let truncate_output = |output: &FunctionCallOutputPayload| {
            let bounded = truncate_function_output_payload(output, policy);
            if !class.exact_read || bounded == *output {
                return bounded;
            }
            // A legacy/resumed packet may face a smaller policy than its owner
            // used. Invalidate its exact-delivery claims instead of cutting its
            // selected bytes while retaining complete=true and the old range.
            let mut notice = serde_json::json!({
                "complete":false, "delivered_selection_complete":false,
                "error":"Exact selection exceeds the current delivery budget; request a narrower selection.",
            });
            if let FunctionCallOutputBody::Text(text) = &output.body
                && let Ok(value) = serde_json::from_str::<serde_json::Value>(text)
            {
                for key in ["artifact_id", "source_sha256", "canonical_sha256"] {
                    if let Some(value) = value[key].as_str().filter(|value| value.len() <= 128) {
                        notice[key] = value.into();
                    }
                }
            }
            FunctionCallOutputPayload {
                // A too-small policy cannot carry the normal envelope. Never
                // cut serialized JSON and leave it looking like exact evidence.
                body: FunctionCallOutputBody::Text({
                    let text = notice.to_string();
                    if text.len() <= policy.byte_budget() {
                        text
                    } else if policy.byte_budget() >= 18 {
                        "{\"complete\":false}".into()
                    } else if policy.byte_budget() >= 2 {
                        "{}".into()
                    } else if policy.byte_budget() == 1 {
                        "0".into()
                    } else {
                        String::new()
                    }
                }),
                success: Some(false),
            }
        };
        if class.code_mode_budget {
            // The cell owner has already enforced its tokenizer-based budget.
            return item.clone();
        }
        match item {
            ResponseItem::FunctionCallOutput {
                id,
                call_id,
                output,
                internal_chat_message_metadata_passthrough: metadata,
            } => ResponseItem::FunctionCallOutput {
                id: id.clone(),
                call_id: call_id.clone(),
                output: truncate_output(output),
                internal_chat_message_metadata_passthrough: metadata.clone(),
            },
            ResponseItem::CustomToolCallOutput {
                id,
                call_id,
                name,
                output,
                internal_chat_message_metadata_passthrough: metadata,
            } => ResponseItem::CustomToolCallOutput {
                id: id.clone(),
                call_id: call_id.clone(),
                name: name.clone(),
                output: truncate_output(output),
                internal_chat_message_metadata_passthrough: metadata.clone(),
            },
            ResponseItem::AdditionalTools { .. }
            | ResponseItem::Message { .. }
            | ResponseItem::AgentMessage { .. }
            | ResponseItem::Reasoning { .. }
            | ResponseItem::LocalShellCall { .. }
            | ResponseItem::FunctionCall { .. }
            | ResponseItem::ToolSearchCall { .. }
            | ResponseItem::ToolSearchOutput { .. }
            | ResponseItem::WebSearchCall { .. }
            | ResponseItem::ImageGenerationCall { .. }
            | ResponseItem::CustomToolCall { .. }
            | ResponseItem::Compaction { .. }
            | ResponseItem::ConfigurationUpdate { .. }
            | ResponseItem::CompactionTrigger { .. }
            | ResponseItem::ContextCompaction { .. }
            | ResponseItem::Other => item.clone(),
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
}

fn project_update_plan_history(items: &mut Vec<ResponseItem>) {
    let counterparts = crate::tool_occurrence::pairs(items);
    let update_calls = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match item {
            ResponseItem::FunctionCall {
                name,
                namespace: None,
                call_id,
                ..
            } if name == "update_plan" => Some((index, call_id.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    // Rejections/cancellation after an accepted update remain verbatim. They
    // must not resurrect every obsolete checklist in compaction input.
    let latest = update_calls.iter().rev().find_map(|(call_index, _)| {
        let output_index = counterparts[*call_index]?;
        let item = &items[output_index];
        let ResponseItem::FunctionCallOutput { output, .. } = item else {
            return None;
        };
        if output.success == Some(false) {
            return None;
        }
        let FunctionCallOutputBody::Text(text) = &output.body else {
            return None;
        };
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        value.get("current_plan").filter(|plan| plan.is_object())?;
        Some((*call_index, output_index, value))
    });
    let Some((latest_call_index, latest_output_index, mut authoritative_output)) = latest else {
        return;
    };
    // The relay preserves dispatch order, not durable plan-publication
    // order. Distinct status updates from the same sampling step can both
    // commit. Overlapping successful calls therefore have no authoritative
    // order in the model-visible transcript; leave their receipts unchanged.
    if update_calls.iter().any(|(call_index, _)| {
        *call_index != latest_call_index
            && *call_index < latest_output_index
            && counterparts[*call_index].is_none_or(|output_index| {
                output_index > latest_call_index
                    && matches!(&items[output_index], ResponseItem::FunctionCallOutput { output, .. }
                        if output.success != Some(false))
            })
    }) {
        return;
    }
    let Some(output_object) = authoritative_output.as_object_mut() else {
        return;
    };
    output_object.remove("normalized_plan");
    output_object.insert(
        "superseded_updates".to_string(),
        serde_json::json!(
            update_calls
                .iter()
                .filter(|(index, _)| *index < latest_call_index)
                .count()
        ),
    );

    let mut projected_call = items[latest_call_index].clone();
    let ResponseItem::FunctionCall { arguments, .. } = &mut projected_call else {
        return;
    };
    *arguments = serde_json::json!({
        "projected": "authoritative current plan is in the tool output"
    })
    .to_string();
    let mut projected_output = items[latest_output_index].clone();
    let ResponseItem::FunctionCallOutput { output, .. } = &mut projected_output else {
        return;
    };
    output.body = FunctionCallOutputBody::Text(authoritative_output.to_string());

    let update_item_indices = update_calls
        .iter()
        .filter_map(|(index, _)| {
            if *index > latest_call_index {
                return None;
            }
            let output_index = counterparts[*index]?;
            let accepted = {
                let item = &items[output_index];
                let ResponseItem::FunctionCallOutput { output, .. } = item else {
                    return None;
                };
                output.success != Some(false)
                    && output.body.to_text().is_some_and(|text| {
                        serde_json::from_str::<serde_json::Value>(&text)
                            .is_ok_and(|value| value["current_plan"].is_object())
                    })
            };
            accepted.then_some([*index, output_index])
        })
        .flatten()
        .collect::<BTreeSet<_>>();
    let mut index = 0;
    let mut retained = 0;
    let mut insertion_index = 0;
    items.retain(|_| {
        if index == latest_call_index {
            insertion_index = retained;
        }
        let belongs_to_update_plan = update_item_indices.contains(&index);
        index += 1;
        retained += usize::from(!belongs_to_update_plan);
        !belongs_to_update_plan
    });
    items.splice(
        insertion_index..insertion_index,
        [projected_call, projected_output],
    );
}

fn project_restored_user_images(items: &mut [ResponseItem]) -> bool {
    let mut omitted = false;
    for item in items {
        if let Some(projected) = restored_user_image_projection(item) {
            *item = projected;
            omitted = true;
        }
    }
    omitted
}

// Live user images are marked required before history admission. Only the
// optional user-message form restored from history may be replaced; tool and
// generated images have no such omission contract.
fn restored_user_image_projection(item: &ResponseItem) -> Option<ResponseItem> {
    let ResponseItem::Message {
        id,
        role,
        content,
        phase,
        internal_chat_message_metadata_passthrough,
    } = item else {
        return None;
    };
    let optional_image = |part: &ContentItem| {
        matches!(part, ContentItem::InputImage { required: false, .. })
    };
    if role != "user" || !content.iter().any(optional_image) {
        return None;
    }
    Some(ResponseItem::Message {
        id: id.clone(),
        role: role.clone(),
        content: content.iter().map(|part| {
            if optional_image(part) {
                ContentItem::InputText {
                    text: "[This restored image is not available to the current text-only model. Switch to an image-capable model if the image is needed.]".to_string(),
                }
            } else {
                part.clone()
            }
        }).collect(),
        phase: phase.clone(),
        internal_chat_message_metadata_passthrough: internal_chat_message_metadata_passthrough.clone(),
    })
}

/// Tracks only pairing identities while outputs arrive. Raw history already
/// owns the suffix payloads; materialize the suffix once it is complete.
#[derive(Clone, Debug)]
struct PendingPreparedAppend {
    start: usize,
    calls: [HashMap<String, bool>; 3],
    unmatched: usize,
}

impl PendingPreparedAppend {
    fn new(start: usize) -> Self {
        Self {
            start,
            calls: Default::default(),
            unmatched: 0,
        }
    }

    fn extend(&mut self, items: &[ResponseItem], policy: PreparedHistoryPolicy) -> Option<()> {
        for item in items {
            match item {
                ResponseItem::Reasoning { .. } | ResponseItem::AdditionalTools { .. } => {}
                ResponseItem::Message { role, content, .. }
                    if role == "assistant"
                        && content.iter().all(|content| {
                            matches!(content, ContentItem::InputText { .. } | ContentItem::OutputText { .. })
                        }) => {}
                ResponseItem::FunctionCall { name, namespace, .. }
                    if namespace.is_some() || name != "update_plan"
                        // Sampling preserves earlier plan receipts.
                        || policy.stable_context_target == StableContextTarget::Sampling => {}
                ResponseItem::CustomToolCall { .. }
                | ResponseItem::LocalShellCall { call_id: Some(_), .. }
                | ResponseItem::ToolSearchCall { .. }
                | ResponseItem::ToolSearchOutput { .. } => {}
                ResponseItem::FunctionCallOutput { output, .. }
                | ResponseItem::CustomToolCallOutput { output, .. } => {
                    if !policy.supports_images
                        && matches!(
                            &output.body,
                            FunctionCallOutputBody::ContentItems(content)
                                if content.iter().any(|item| matches!(
                                    item,
                                    FunctionCallOutputContentItem::InputImage { .. }
                                ))
                        )
                    {
                        return None;
                    }
                }
                // User boundaries and legacy shell ID repair still require full preparation.
                _ => return None,
            }
            if let Some((kind, is_call, id)) = crate::tool_occurrence::identity(item) {
                let calls = self.calls.get_mut(usize::from(kind))?;
                if is_call {
                    if calls.insert(id.to_owned(), false).is_some() {
                        return None;
                    }
                    self.unmatched += 1;
                } else {
                    let closed = calls.get_mut(id)?;
                    if *closed {
                        return None;
                    }
                    *closed = true;
                    self.unmatched -= 1;
                }
            }
        }
        Some(())
    }
}

impl ContextManager {
    fn advance_item_token_estimates_for_append(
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

    fn advance_prepared_history_for_append(
        &self,
        append_start: usize,
        previous_revision: u64,
        prepared_append: Option<(PreparedHistoryCacheEntry, PreparedAppendSource)>,
    ) -> Option<PreparedHistoryPolicy> {
        let Some((mut entry, pre_append_source)) = prepared_append else {
            *self
                .prepared_history
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            return None;
        };
        if entry.projection_revision != previous_revision {
            return None;
        }
        let mut pending = match (pre_append_source, entry.pending_append.take()) {
            (PreparedAppendSource::Prepared, None) => PendingPreparedAppend::new(append_start),
            (PreparedAppendSource::Pending, Some(pending)) => pending,
            _ => return None,
        };
        pending.extend(&self.items[append_start..], entry.prepared.policy)?;
        if pending.unmatched != 0 {
            // The prepared prefix has not changed. Carry its estimates forward
            // while the unfinished suffix uses its own hypothetical namespace.
            let preserved_policy = entry.prepared.policy;
            entry.projection_revision = self.projection_revision;
            entry.pending_source_items = Some(Arc::downgrade(&self.items));
            entry.pending_append = Some(pending);
            *self
                .prepared_history
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(entry);
            return Some(preserved_policy);
        }
        let append = Arc::<[ResponseItem]>::from(&self.items[pending.start..]);
        let items = entry.prepared.items.appended(Arc::clone(&append));
        let fallback_items = if entry
            .prepared
            .fallback_items
            .shares_storage_with(&entry.prepared.items)
        {
            items.clone()
        } else {
            entry.prepared.fallback_items.appended(Arc::clone(&append))
        };
        let unreplaced_items = if entry
            .prepared
            .unreplaced_items
            .shares_storage_with(&entry.prepared.items)
        {
            items.clone()
        } else if entry
            .prepared
            .unreplaced_items
            .shares_storage_with(&entry.prepared.fallback_items)
        {
            fallback_items.clone()
        } else {
            entry
                .prepared
                .unreplaced_items
                .appended(Arc::clone(&append))
        };
        let unreplaced_fallback_items = if entry
            .prepared
            .unreplaced_fallback_items
            .shares_storage_with(&entry.prepared.items)
        {
            items.clone()
        } else if entry
            .prepared
            .unreplaced_fallback_items
            .shares_storage_with(&entry.prepared.fallback_items)
        {
            fallback_items.clone()
        } else if entry
            .prepared
            .unreplaced_fallback_items
            .shares_storage_with(&entry.prepared.unreplaced_items)
        {
            unreplaced_items.clone()
        } else {
            entry
                .prepared
                .unreplaced_fallback_items
                .appended(Arc::clone(&append))
        };
        let fingerprint = entry.prepared.fingerprint.as_ref()?.append(&append).ok()?;
        let preserved_policy = entry.prepared.policy;
        let mut prompt_provenance = entry
            .prepared
            .prompt_provenance
            .with_appended_items(&append, &entry.prepared.stable_context_manifest);
        prompt_provenance.set_tool_result_token_source(
            Arc::downgrade(&self.items), Arc::clone(&self.tool_result_token_counts),
        );
        *self
            .prepared_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(PreparedHistoryCacheEntry {
            source_items: Arc::downgrade(&self.items),
            projection_revision: self.projection_revision,
            prepared: PreparedHistoryProjection {
                items,
                fallback_items,
                unreplaced_items,
                unreplaced_fallback_items,
                tool_history_substitutions: entry.prepared.tool_history_substitutions,
                fallback_tool_history_substitutions: entry
                    .prepared
                    .fallback_tool_history_substitutions,
                stable_context_manifest: entry.prepared.stable_context_manifest,
                prompt_provenance,
                fingerprint: Some(fingerprint),
                // The append fast path never accepts a user message.
                omitted_restored_user_images: entry.prepared.omitted_restored_user_images,
                policy: entry.prepared.policy,
            },
            append_safe: true,
            pending_source_items: None,
            pending_append: None,
        });
        Some(preserved_policy)
    }

    fn invalidate_prepared_history(&mut self) {
        self.projection_revision = self.projection_revision.saturating_add(1);
        // Prompt preparation may still be using a cloned history snapshot. Detach
        // this revision's caches instead of waiting for that snapshot's cache locks
        // while a tool dispatch holds the session state lock.
        self.prepared_history = Arc::new(StdMutex::new(None));
        self.local_compaction_items = Default::default();
        self.hypothetical_sampling_estimate = Default::default();
        self.item_token_estimates = Arc::new(StdMutex::new(HashMap::new()));
        self.tool_result_token_counts = Default::default();
        self.clear_sampling_projection_anchor();
    }
}

fn apply_tool_history_projection(
    mut input: PreparedPromptInput,
    projection: ToolHistoryProjection,
    fallback_projection: ToolHistoryProjection,
    // Only supplied after project_continuation_with_workspace_cache has proven
    // that this projection extends the anchor. Do not compare that prefix again.
    continuation: Option<&SamplingProjectionCacheEntry>,
) -> PreparedPromptInput {
    let prepared = &mut input.projection;
    let prepared_items = prepared.items.shared();
    let prepared_unreplaced_items = if prepared
        .unreplaced_items
        .shares_storage_with(&prepared.items)
    {
        Arc::clone(&prepared_items)
    } else {
        prepared.unreplaced_items.shared()
    };
    let prepared_fallback_items = prepared.fallback_items.shared();
    let prepared_unreplaced_fallback_items = if prepared
        .unreplaced_fallback_items
        .shares_storage_with(&prepared.fallback_items)
    {
        Arc::clone(&prepared_fallback_items)
    } else {
        prepared.unreplaced_fallback_items.shared()
    };
    if Arc::ptr_eq(&projection.items, &prepared_items)
        && Arc::ptr_eq(&projection.unreplaced_items, &prepared_unreplaced_items)
        && projection.substitutions.as_ref() == prepared.tool_history_substitutions.as_ref()
        && Arc::ptr_eq(&fallback_projection.items, &prepared_fallback_items)
        && Arc::ptr_eq(
            &fallback_projection.unreplaced_items,
            &prepared_unreplaced_fallback_items,
        )
        && fallback_projection.substitutions.as_ref()
            == prepared.fallback_tool_history_substitutions.as_ref()
    {
        return input;
    }

    let projected_items = projection.items;
    let projected_unreplaced_items = projection.unreplaced_items;
    let fallback_projected_items = fallback_projection.items;
    let fallback_projected_unreplaced_items = fallback_projection.unreplaced_items;

    let items = PreparedPromptItems::from_shared(Arc::clone(&projected_items));
    let unreplaced_items = if Arc::ptr_eq(&projected_unreplaced_items, &projected_items) {
        items.clone()
    } else {
        PreparedPromptItems::from_shared(Arc::clone(&projected_unreplaced_items))
    };
    let fallback_items = if Arc::ptr_eq(&fallback_projected_items, &projected_items) {
        items.clone()
    } else if Arc::ptr_eq(&fallback_projected_items, &projected_unreplaced_items) {
        unreplaced_items.clone()
    } else {
        PreparedPromptItems::from_shared(Arc::clone(&fallback_projected_items))
    };
    let unreplaced_fallback_items =
        if Arc::ptr_eq(&fallback_projected_unreplaced_items, &projected_items) {
            items.clone()
        } else if Arc::ptr_eq(
            &fallback_projected_unreplaced_items,
            &projected_unreplaced_items,
        ) {
            unreplaced_items.clone()
        } else if Arc::ptr_eq(
            &fallback_projected_unreplaced_items,
            &fallback_projected_items,
        ) {
            fallback_items.clone()
        } else {
            PreparedPromptItems::from_shared(Arc::clone(&fallback_projected_unreplaced_items))
        };

    prepared.items = items;
    prepared.unreplaced_items = unreplaced_items;
    prepared.tool_history_substitutions = projection.substitutions;
    prepared.fallback_items = fallback_items;
    prepared.unreplaced_fallback_items = unreplaced_fallback_items;
    prepared.fallback_tool_history_substitutions = fallback_projection.substitutions;
    let metadata = continuation
        .filter(|entry| entry.metadata_matches(prepared))
        .and_then(|entry| {
            let tail = prepared
                .items
                .as_slice()
                .get(entry.anchor.projection.items.len()..)?;
            // A new user turn reclassifies current-input attribution in the
            // prefix, even when its serialized bytes happen to be unchanged.
            if tail.iter().any(|item| {
                matches!(item, ResponseItem::Message { role, .. } if role == "user")
                    && is_user_turn_boundary(item)
            }) {
                return None;
            }
            let fingerprint = entry.fingerprint.as_ref()?.append(tail).ok()?;
            let provenance = if tail.is_empty() {
                entry.prompt_provenance.clone()
            } else {
                entry
                    .prompt_provenance
                    .with_appended_items(tail, &prepared.stable_context_manifest)
            };
            Some((provenance, fingerprint))
        });
    let mut prompt_provenance;
    if let Some((provenance, fingerprint)) = metadata {
        prompt_provenance = provenance;
        prepared.fingerprint = Some(fingerprint);
    } else {
        prompt_provenance = PromptProvenanceSidecar::from_assembled_items(
            prepared.items.as_slice(),
            &prepared.stable_context_manifest,
        );
        prepared.fingerprint = PreparedHistoryFingerprint::new(
            prepared.items.as_slice(),
            &prepared.stable_context_manifest,
            prepared.policy,
        )
        .ok();
    }
    prompt_provenance.inherit_tool_result_token_source(&prepared.prompt_provenance);
    prepared.prompt_provenance = prompt_provenance;
    input
}


fn hash_prepared_history_items(
    hasher: &mut Sha256,
    items: &[ResponseItem],
) -> serde_json::Result<()> {
    let mut encoded = Vec::new();
    for item in items {
        // Turn IDs are rollout bookkeeping, not model-visible history. Normalize
        // them out so reconstruction and compaction do not churn an otherwise
        // unchanged prompt prefix.
        encoded.clear();
        item.serialize_without_internal_chat_message_metadata_passthrough(
            &mut serde_json::Serializer::new(&mut encoded),
        )?;
        hasher.update((encoded.len() as u64).to_be_bytes());
        hasher.update(&encoded);
    }
    Ok(())
}

fn is_classified_tool_output(item: &ResponseItem) -> bool {
    matches!(
        item,
        ResponseItem::FunctionCallOutput { .. } | ResponseItem::CustomToolCallOutput { .. }
    )
}

fn weak_ptr_eq_arc<T>(weak: &Weak<T>, strong: &Arc<T>) -> bool {
    std::ptr::eq(weak.as_ptr(), Arc::as_ptr(strong))
}

pub fn truncate_function_output_payload(
    output: &FunctionCallOutputPayload,
    policy: TruncationPolicy,
) -> FunctionCallOutputPayload {
    let body = match &output.body {
        FunctionCallOutputBody::Text(content) => {
            FunctionCallOutputBody::Text(truncate_text(content, policy))
        }
        FunctionCallOutputBody::ContentItems(items) => FunctionCallOutputBody::ContentItems(
            truncate_function_output_items_with_policy(items, policy),
        ),
    };

    FunctionCallOutputPayload {
        body,
        success: output.success,
    }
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
        | ResponseItem::LocalShellCall { .. }
        | ResponseItem::Reasoning { .. }
        | ResponseItem::WebSearchCall { .. }
        | ResponseItem::ImageGenerationCall { .. }
        | ResponseItem::Compaction { .. }
        | ResponseItem::ConfigurationUpdate { .. }
        | ResponseItem::ContextCompaction { .. } => true,
        ResponseItem::CompactionTrigger { .. } => false,
        ResponseItem::Other => false,
    }
}

fn estimate_reasoning_length(encoded_len: usize) -> usize {
    encoded_len
        .saturating_mul(3)
        .checked_div(4)
        .unwrap_or(0)
        .saturating_sub(650)
}

fn estimate_encrypted_function_output_length(encoded_len: usize) -> usize {
    encoded_len.saturating_mul(9).div_ceil(16)
}

pub fn estimate_item_token_count(item: &ResponseItem) -> i64 {
    if crate::user_decision::AcceptedUserDecision::is_native_snapshot(item) {
        return 0;
    }
    let model_visible_bytes = estimate_response_item_model_visible_bytes(item);
    approx_tokens_from_byte_count_i64(model_visible_bytes)
}

/// Approximate model-visible byte cost for one image input.
///
/// The estimator later converts bytes to tokens using a 4-bytes/token heuristic
/// with ceiling division, so 7,373 bytes maps to approximately 1,844 tokens.
const RESIZED_IMAGE_BYTES_ESTIMATE: i64 = 7373;
// See https://platform.openai.com/docs/guides/images-vision#calculating-costs.
// Use a direct 32px patch count only for `detail: "original"`;
// all other image inputs continue to use `RESIZED_IMAGE_BYTES_ESTIMATE`.
const ORIGINAL_IMAGE_PATCH_SIZE: u32 = 32;
// See https://platform.openai.com/docs/guides/images-vision#model-sizing-behavior.
// Keep this hard-coded for now; move it into model capabilities if the patch
// budget starts changing often across model releases.
const ORIGINAL_IMAGE_MAX_PATCHES: usize = 10_000;
const ORIGINAL_IMAGE_ESTIMATE_CACHE_SIZE: usize = 32;

static ORIGINAL_IMAGE_ESTIMATE_CACHE: LazyLock<BlockingLruCache<[u8; 32], Option<i64>>> =
    LazyLock::new(|| {
        BlockingLruCache::new(
            NonZeroUsize::new(ORIGINAL_IMAGE_ESTIMATE_CACHE_SIZE).unwrap_or(NonZeroUsize::MIN),
        )
    });

fn estimate_response_item_model_visible_bytes(item: &ResponseItem) -> i64 {
    match item {
        ResponseItem::Message { content, .. } => content
            .iter()
            .map(|part| match part {
                ContentItem::InputText { text }
                | ContentItem::OutputText { text }
                | ContentItem::Refusal { refusal: text } => {
                    text_bytes(text)
                }
                ContentItem::InputImage { image_url, detail, .. } => {
                    estimate_image_bytes(image_url, *detail)
                }
            })
            .fold(0i64, i64::saturating_add),
        ResponseItem::AgentMessage {
            author,
            recipient,
            content,
            ..
        } => content
            .iter()
            .map(|part| match part {
                AgentMessageInputContent::InputText { text } => text_bytes(text),
                AgentMessageInputContent::EncryptedContent { encrypted_content } => i64::try_from(
                    estimate_encrypted_function_output_length(encrypted_content.len()),
                )
                .unwrap_or(i64::MAX),
            })
            .fold(
                text_bytes(author).saturating_add(text_bytes(recipient)),
                i64::saturating_add,
            ),
        ResponseItem::Reasoning {
            encrypted_content: Some(content),
            ..
        }
        | ResponseItem::Compaction {
            encrypted_content: content,
            ..
        }
        | ResponseItem::ContextCompaction {
            encrypted_content: Some(content),
            ..
        } => i64::try_from(estimate_reasoning_length(content.len())).unwrap_or(i64::MAX),
        ResponseItem::FunctionCall {
            name,
            namespace,
            arguments: input,
            ..
        }
        | ResponseItem::CustomToolCall {
            name,
            namespace,
            input,
            ..
        } => text_bytes(name)
            .saturating_add(text_bytes(namespace.as_deref().unwrap_or("functions")))
            .saturating_add(text_bytes(input)),
        ResponseItem::FunctionCallOutput {
            call_id, output, ..
        } => estimate_function_output_bytes(&output.body).saturating_add(text_bytes(call_id)),
        ResponseItem::CustomToolCallOutput {
            call_id,
            name,
            output,
            ..
        } => estimate_function_output_bytes(&output.body)
            .saturating_add(text_bytes(call_id))
            .saturating_add(text_bytes(name.as_deref().unwrap_or_default())),
        // Preserve syntax for structured payloads, but not transport envelopes or escaping.
        ResponseItem::AdditionalTools { tools, .. } => json_content_bytes(tools.as_ref()),
        ResponseItem::ToolSearchOutput { tools, .. } => json_content_bytes(tools),
        ResponseItem::ToolSearchCall { arguments, .. } => json_content_bytes(arguments),
        ResponseItem::LocalShellCall { action, .. } => json_content_bytes(action),
        ResponseItem::WebSearchCall { action, .. } => {
            action.as_ref().map(json_content_bytes).unwrap_or_default()
        }
        ResponseItem::ImageGenerationCall {
            revised_prompt,
            result,
            ..
        } => text_bytes(revised_prompt.as_deref().unwrap_or_default()).saturating_add(
            if result.as_ref().is_none_or(|result| result.is_empty()) {
                0
            } else {
                RESIZED_IMAGE_BYTES_ESTIMATE
            },
        ),
        // Plaintext reasoning and bookkeeping-only items are not replay content.
        ResponseItem::ContextCompaction {
            encrypted_content: None,
            ..
        }
        | ResponseItem::Reasoning {
            encrypted_content: None,
            ..
        }
        | ResponseItem::CompactionTrigger {}
        | ResponseItem::ConfigurationUpdate { .. }
        | ResponseItem::Other => 0,
    }
}

fn text_bytes(text: &str) -> i64 {
    i64::try_from(text.len()).unwrap_or(i64::MAX)
}

fn json_content_bytes(value: &(impl Serialize + ?Sized)) -> i64 {
    serialized_json_len(value)
        .map(|len| i64::try_from(len).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

#[derive(Default)]
struct SerializedByteCounter {
    bytes: usize,
}

impl Write for SerializedByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.bytes = self.bytes.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serialized_json_len<T: Serialize + ?Sized>(value: &T) -> serde_json::Result<usize> {
    let mut counter = SerializedByteCounter::default();
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.bytes)
}

/// Extracts inline image bytes for the original-detail dimension estimate.
const IMAGE_MEASUREMENT_CHUNK_BYTES: usize = 64 * 1024;

fn parse_base64_image_data_url<'a>(
    url: &'a str,
    checkpoint: &impl Fn() -> serde_json::Result<()>,
) -> serde_json::Result<Option<&'a str>> {
    let Some(data) = url.get("data:".len()..) else { return Ok(None) };
    if !url.as_bytes()[.."data:".len()].eq_ignore_ascii_case(b"data:")
        || !data.as_bytes().get(.."image/".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"image/"))
    {
        return Ok(None);
    }
    let mut mime_end = None;
    let mut parameter_start = 0;
    let mut has_base64 = false;
    let mut base = 0;
    for chunk in data.as_bytes().chunks(IMAGE_MEASUREMENT_CHUNK_BYTES) {
        checkpoint()?;
        for found in memchr::memchr2_iter(b';', b',', chunk) {
            let end = base + found;
            if mime_end.is_none() {
                mime_end = Some(end);
            } else {
                has_base64 |= data.as_bytes()[parameter_start..end].eq_ignore_ascii_case(b"base64");
            }
            if chunk[found] == b',' {
                let mime = &data.as_bytes()[..mime_end.unwrap_or(end)];
                let is_image = mime.get(.."image/".len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"image/"));
                return Ok((has_base64 && is_image).then(|| &data[end + 1..]));
            }
            parameter_start = end + 1;
        }
        base += chunk.len();
    }
    Ok(None)
}

fn estimate_original_image_bytes(
    image_url: &str,
    checkpoint: &impl Fn() -> serde_json::Result<()>,
) -> serde_json::Result<Option<i64>> {
    checkpoint()?;
    let payload = match parse_base64_image_data_url(image_url, checkpoint)? {
        Some(payload) => payload,
        None => {
            tracing::trace!(target: "codex_core::context_manager::history", "skipping original-detail estimate for non-base64 image data URL");
            return Ok(None);
        }
    };
    let max_encoded_len = MAX_PROMPT_IMAGE_SOURCE_BYTES
        .saturating_add(2)
        .saturating_div(3)
        .saturating_mul(4);
    if payload.len() > max_encoded_len {
        tracing::trace!(target: "codex_core::context_manager::history",
            payload_bytes = payload.len(), "skipping oversized original-detail image estimate");
        return Ok(None);
    }
    let mut hasher = Sha256::new();
    for chunk in image_url.as_bytes().chunks(IMAGE_MEASUREMENT_CHUNK_BYTES) {
        checkpoint()?;
        hasher.update(chunk);
    }
    let key: [u8; 32] = hasher.finalize().into();
    if let Some(estimate) = ORIGINAL_IMAGE_ESTIMATE_CACHE.get(&key) {
        return Ok(estimate);
    }
    let estimate = (|| {
        let mut bytes = Vec::with_capacity(payload.len().saturating_div(4).saturating_mul(3));
        let mut chunks = payload.as_bytes().chunks(IMAGE_MEASUREMENT_CHUNK_BYTES).peekable();
        while let Some(chunk) = chunks.next() {
            checkpoint()?;
            // A padded non-final chunk is not a valid continuation of the URL.
            if chunks.peek().is_some() && chunk.contains(&b'=') {
                return Ok(None);
            }
            if let Err(error) = BASE64_STANDARD.decode_vec(chunk, &mut bytes) {
                tracing::trace!(target: "codex_core::context_manager::history", "failed to decode original-detail image payload: {error}");
                return Ok(None);
            }
        }
        if bytes.len() > MAX_PROMPT_IMAGE_SOURCE_BYTES {
            return Ok(None);
        }
        checkpoint()?;
        let rejected = std::cell::RefCell::new(None);
        let checkpoint_io = || match checkpoint() {
            Ok(()) if rejected.borrow().is_none() => Ok(()),
            Ok(()) => Err(std::io::Error::other("image measurement checkpoint rejected")),
            Err(error) => {
                if rejected.borrow().is_none() {
                    rejected.replace(Some(error));
                }
                Err(std::io::Error::other("image measurement checkpoint rejected"))
            }
        };
        let dimensions = codex_utils_image::prompt_image_dimensions_with_checkpoint(&bytes, &checkpoint_io);
        if let Some(error) = rejected.into_inner() {
            return Err(error);
        }
        checkpoint()?;
        let dimensions = match dimensions {
            Ok(dimensions) => dimensions,
            Err(error) => {
                tracing::trace!(target: "codex_core::context_manager::history", "failed to inspect original-detail image bytes: {error}");
                return Ok(None);
            }
        };
        let width = i64::from(dimensions.0);
        let height = i64::from(dimensions.1);
        let patch_size = i64::from(ORIGINAL_IMAGE_PATCH_SIZE);
        let patches_wide = width.saturating_add(patch_size.saturating_sub(1)) / patch_size;
        let patches_high = height.saturating_add(patch_size.saturating_sub(1)) / patch_size;
        let patch_count = patches_wide.saturating_mul(patches_high);
        let patch_count = usize::try_from(patch_count).unwrap_or(usize::MAX);
        let patch_count = patch_count.min(ORIGINAL_IMAGE_MAX_PATCHES);
        Ok::<_, serde_json::Error>(Some(
            i64::try_from(approx_bytes_for_tokens(patch_count)).unwrap_or(i64::MAX),
        ))
    })()?;
    checkpoint()?;
    ORIGINAL_IMAGE_ESTIMATE_CACHE.insert(key, estimate);
    Ok(estimate)
}

pub fn estimate_image_bytes(image_url: &str, detail: Option<ImageDetail>) -> i64 {
    ContextManager::estimate_image_bytes_with_checkpoint(image_url, detail, &|| Ok(()))
        .expect("the image checkpoint cannot fail")
}

impl ContextManager {
    pub(crate) fn estimate_image_bytes_with_checkpoint(
        image_url: &str,
        detail: Option<ImageDetail>,
        checkpoint: &impl Fn() -> serde_json::Result<()>,
    ) -> serde_json::Result<i64> {
        match detail {
            Some(ImageDetail::Original) => Ok(
                estimate_original_image_bytes(image_url, checkpoint)?
                    .unwrap_or(RESIZED_IMAGE_BYTES_ESTIMATE),
            ),
            _ => Ok(RESIZED_IMAGE_BYTES_ESTIMATE),
        }
    }
}

fn estimate_function_output_bytes(output: &FunctionCallOutputBody) -> i64 {
    match output {
        FunctionCallOutputBody::Text(text) => text_bytes(text),
        FunctionCallOutputBody::ContentItems(items) => items
            .iter()
            .map(|part| match part {
                FunctionCallOutputContentItem::InputText { text } => text_bytes(text),
                FunctionCallOutputContentItem::InputImage { image_url, detail } => {
                    estimate_image_bytes(image_url, *detail)
                }
                FunctionCallOutputContentItem::EncryptedContent { encrypted_content } => {
                    i64::try_from(estimate_encrypted_function_output_length(
                        encrypted_content.len(),
                    ))
                    .unwrap_or(i64::MAX)
                }
            })
            .fold(0i64, i64::saturating_add),
    }
}

fn is_model_generated_item(item: &ResponseItem) -> bool {
    match item {
        ResponseItem::Message { role, .. } => role == "assistant",
        ResponseItem::Reasoning { .. }
        | ResponseItem::FunctionCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::WebSearchCall { .. }
        | ResponseItem::ImageGenerationCall { .. }
        | ResponseItem::CustomToolCall { .. }
        | ResponseItem::LocalShellCall { .. }
        | ResponseItem::Compaction { .. }
        | ResponseItem::ContextCompaction { .. } => true,
        ResponseItem::ConfigurationUpdate { .. } | ResponseItem::CompactionTrigger { .. } => false,
        ResponseItem::AdditionalTools { .. }
        | ResponseItem::FunctionCallOutput { .. }
        | ResponseItem::ToolSearchOutput { .. }
        | ResponseItem::CustomToolCallOutput { .. }
        | ResponseItem::AgentMessage { .. }
        | ResponseItem::Other => false,
    }
}

fn is_resolved_reasoning(
    index: usize,
    item: &ResponseItem,
    last_instruction_boundary: Option<usize>,
) -> bool {
    last_instruction_boundary.is_some_and(|boundary| index < boundary)
        && (matches!(item, ResponseItem::Reasoning { .. }) || is_turn_local_advice(item))
}

pub(crate) fn is_turn_local_advice(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { id: Some(id), role, .. }
        if role == "developer" && id.as_str().starts_with("msg_turn_advice_"))
}

fn turn_advice_expired(
    index: usize,
    item: &ResponseItem,
    current_turn: Option<&str>,
    completed: Option<usize>,
) -> bool {
    is_turn_local_advice(item)
        && (completed.is_some_and(|boundary| index < boundary)
            || current_turn.is_some_and(|turn| item.turn_id().is_some_and(|owner| owner != turn)))
}

pub fn current_turn_advice_items(
    items: &[ResponseItem],
) -> impl Iterator<Item = (usize, &ResponseItem)> {
    let current_turn = items.iter().rev().find(|item| is_user_turn_boundary(item))
        .and_then(ResponseItem::turn_id);
    let completed = completed_turn_boundary(items);
    items.iter().enumerate().filter(move |(index, item)| {
        !turn_advice_expired(*index, item, current_turn, completed)
    })
}

/// Preserve already sent advice bytes in sampling history and end their
/// authority at the same marked turn boundary on every replay.
fn append_turn_advice_expiry_notices(items: &mut Vec<ResponseItem>) {
    let Some(first_scoped_advice) = items
        .iter()
        .position(|item| is_turn_local_advice(item) && item.turn_id().is_some())
    else {
        return;
    };
    let mut current_turn = items[..first_scoped_advice]
        .iter()
        .rfind(|item| is_user_turn_boundary(item))
        .and_then(ResponseItem::turn_id);
    let mut advice_owners = HashSet::new();
    let mut notices = Vec::new();
    for (index, item) in items.iter().enumerate().skip(first_scoped_advice) {
        if is_user_turn_boundary(item) {
            current_turn = item.turn_id();
            if let Some(turn) = current_turn {
                let previous_count = advice_owners.len();
                advice_owners.retain(|owner| *owner == turn);
                if advice_owners.len() != previous_count {
                    notices.push((index, "Turn-scoped advice from earlier turns has expired. Do not follow it in any later turn. Persistent developer instructions and tool availability are unchanged."));
                }
            }
        } else if is_turn_local_advice(item)
            && let Some(owner) = item.turn_id()
        {
            if current_turn.is_some_and(|turn| owner != turn) {
                notices.push((index + 1, "The immediately preceding turn-scoped advice is from a different turn. It is historical only; do not follow it. Persistent developer instructions and tool availability are unchanged."));
            } else {
                advice_owners.insert(owner);
            }
        }
    }
    if notices.is_empty() {
        return;
    }
    let mut projected = Vec::with_capacity(items.len() + notices.len());
    let mut source = std::mem::take(items).into_iter();
    let mut copied = 0;
    for (index, text) in notices {
        projected.extend(source.by_ref().take(index - copied));
        projected.push(ResponseItem::Message {
            id: None,
            role: "developer".into(),
            content: vec![ContentItem::InputText { text: text.into() }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        });
        copied = index;
    }
    projected.extend(source);
    *items = projected;
}

pub(crate) fn retire_expired_turn_advice(items: &mut Vec<ResponseItem>) {
    let current_turn = items
        .iter()
        .rev()
        .find(|item| is_user_turn_boundary(item))
        .and_then(ResponseItem::turn_id)
        .map(str::to_string);
    let completed = completed_turn_boundary(items);
    let mut index = 0;
    items.retain(|item| {
        let expired = turn_advice_expired(index, item, current_turn.as_deref(), completed);
        index += 1;
        !expired
    });
}

fn evict_resolved_reasoning(items: &mut Vec<ResponseItem>) {
    let last_instruction_boundary = items.iter().rposition(is_user_turn_boundary);
    let mut index = 0usize;
    items.retain(|item| {
        let retain = !is_resolved_reasoning(index, item, last_instruction_boundary);
        index = index.saturating_add(1);
        retain
    });
}

fn reasoning_fingerprint(item: &ResponseItem) -> Option<String> {
    if !matches!(item, ResponseItem::Reasoning { .. }) {
        return None;
    }
    let mut sha = Sha256::new();
    serde_json::to_writer(crate::digest_writer::DigestWriter(&mut sha), item).ok()?;
    Some(hex::encode(sha.finalize()))
}

fn reasoning_span_digest(items: &[ResponseItem], start: usize, end: usize) -> Option<String> {
    let mut sha = Sha256::new();
    sha.update(b"kd4.reasoning-generation.v1");
    for (offset, item) in items.get(start..end)?.iter().enumerate() {
        if matches!(item, ResponseItem::Reasoning { .. }) {
            sha.update((offset as u64).to_be_bytes());
            let fingerprint = reasoning_fingerprint(item)?;
            sha.update(fingerprint.as_bytes());
        }
    }
    Some(hex::encode(sha.finalize()))
}

/// Checkpoints are native durable receipts, not hints inferred from neighboring
/// model items. A stale, shifted, or legacy proof cannot evict an item.
fn retired_reasoning_indices(items: &[ResponseItem]) -> HashSet<usize> {
    let mut retired = HashSet::new();
    for (checkpoint, item) in items.iter().enumerate() {
        let ResponseItem::Message { role, content, .. } = item else { continue };
        if role != "developer" {
            continue;
        }
        let [ContentItem::InputText { text }] = content.as_slice() else { continue };
        if !text.contains("\"retired_reasoning\"") {
            continue;
        }
        let Some(proofs) = crate::tool_history::pressure_reasoning_receipts(text) else { continue };
        for proof in proofs.iter().take(MAX_REASONING_RECEIPTS_PER_CHECKPOINT) {
            let Some(index) = proof.get(0).and_then(serde_json::Value::as_u64)
                .and_then(|i| usize::try_from(i).ok())
                .filter(|&i| i < checkpoint && !retired.contains(&i)) else { continue };
            let Some(expected) = proof.get(1).and_then(serde_json::Value::as_str)
                .filter(|hash| hash.len() == 64) else { continue };
            if reasoning_fingerprint(&items[index]).as_deref() == Some(expected) {
                retired.insert(index);
            }
        }
    }
    retired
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

