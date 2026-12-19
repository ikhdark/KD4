mod tool_results;

use super::measurement::checkpointed_hash_update;
use super::measurement::CheckpointWriter;
use super::measurement::content_aware_serialized_tokens_with_checkpoint;
use super::measurement::invalid_measured_message;
use super::measurement::message_content_slices;
use super::measurement::sequence_envelope_bytes;
use super::PromptContextCategory;
use super::PromptItemProvenance;
use super::PromptProvenanceSidecar;
use super::response_item_fingerprint_with_checkpoint;
use tool_results::RetainedToolResultTokenLookup;
use codex_otel::ModelToolResultTelemetry;
use codex_protocol::models::ResponseItem;
use serde_json::value::RawValue;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::collections::HashMap;

const CATEGORY_HASH_DOMAIN: &[u8] = b"codex.prompt-context-category.v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PromptContextMeasurement {
    pub category: &'static str,
    pub serialized_bytes: u64,
    pub estimated_tokens: u64,
    pub sha256: String,
    pub unchanged_from_previous_request: bool,
    #[serde(skip_serializing)]
    pub hash: [u8; 32],
}

#[derive(Debug)]
struct CategoryAccumulator {
    serialized_bytes: u64,
    estimated_tokens: u64,
    hasher: Sha256,
}

impl CategoryAccumulator {
    fn new(category: PromptContextCategory) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(CATEGORY_HASH_DOMAIN);
        hasher.update(category.as_str().as_bytes());
        Self {
            serialized_bytes: 0,
            estimated_tokens: 0,
            hasher,
        }
    }
}

#[derive(Debug, Default)]
pub struct PromptContextBreakdown {
    /// Length of the leading run of input items whose contributions are all
    /// fixed-prefix categories: the provider-cacheable fixed prefix.
    pub fixed_prefix_item_count: usize,
    /// One record per inclusion, without deduplication across items or requests.
    pub tool_result_attribution: Vec<ModelToolResultTelemetry>,
    fixed_contribution_count: usize,
    /// Every recorded contribution, fixed or not. Compared with the fixed
    /// count, it shows whether one item contributed only fixed categories.
    contribution_count: usize,
    /// Set by the first input item with any non-fixed contribution. Fixed
    /// categories after it (for example a notice appended after history) are
    /// appended context and cannot extend or invalidate the cacheable prefix.
    prefix_closed: bool,
    categories: BTreeMap<PromptContextCategory, CategoryAccumulator>,
}

type ToolOrigins<'a> = HashMap<&'a str, Option<(&'a str, Option<&'a str>)>>;

impl PromptContextBreakdown {
    fn tool_origins<'a>(
        items: &'a [impl Borrow<ResponseItem>],
        checkpoint: &impl Fn() -> serde_json::Result<()>,
    ) -> serde_json::Result<ToolOrigins<'a>> {
        let mut origins = HashMap::new();
        for item in items {
            checkpoint()?;
            let (call_id, name, namespace) = match item.borrow() {
                ResponseItem::FunctionCall { call_id, name, namespace, .. }
                | ResponseItem::CustomToolCall { call_id, name, namespace, .. } =>
                    (call_id.as_str(), name.as_str(), namespace.as_deref()),
                _ => continue,
            };
            let origin = Some((name, namespace));
            origins.entry(call_id).and_modify(|previous| {
                if *previous != origin {
                    *previous = None;
                }
            }).or_insert(origin);
        }
        Ok(origins)
    }

    pub fn from_response_items(
        items: &[ResponseItem],
        sidecar: &PromptProvenanceSidecar,
    ) -> serde_json::Result<Self> {
        Self::from_response_items_with_embedded_base(items, sidecar, None)
    }

    /// Logical measurement with the same indexed BaseSystem override as wire measurement.
    pub fn from_response_items_with_embedded_base(
        items: &[ResponseItem],
        sidecar: &PromptProvenanceSidecar,
        embedded_base_index: Option<usize>,
    ) -> serde_json::Result<Self> {
        Self::from_response_items_with_checkpoint(items, sidecar, embedded_base_index, &|| Ok(()))
    }

    pub fn from_response_items_with_checkpoint(
        items: &[impl Borrow<ResponseItem>],
        sidecar: &PromptProvenanceSidecar,
        embedded_base_index: Option<usize>,
        checkpoint: &impl Fn() -> serde_json::Result<()>,
    ) -> serde_json::Result<Self> {
        checkpoint()?;
        let mut breakdown = Self::default();
        let origins = Self::tool_origins(items, checkpoint)?;
        let retained_tokens = RetainedToolResultTokenLookup::new(sidecar, checkpoint)?;
        let aligned_offset = items.len().saturating_sub(sidecar.aligned_items.len);
        let aligned = sidecar.aligned_items_with_offset(aligned_offset);
        for (index, (item, aligned)) in items.iter().zip(aligned).enumerate() {
            checkpoint()?;
            let item = item.borrow();
            let serialization_started = (matches!(item,
                ResponseItem::FunctionCallOutput { .. } | ResponseItem::CustomToolCallOutput { .. })
                && tracing::enabled!(target: "codex.prompt_measurement", tracing::Level::DEBUG))
                .then(std::time::Instant::now);
            let mut writer = CheckpointWriter::new(Vec::new(), checkpoint);
            serde_json::to_writer(&mut writer, &codex_protocol::models::ProviderItem(item))?;
            checkpoint()?;
            let serialized_item = writer.inner;
            if let Some(started) = serialization_started {
                tracing::debug!(target: "codex.prompt_measurement",
                    measurement_phase = "tool_result_serialization", input_index = index,
                    serialized_bytes = serialized_item.len() as u64,
                    elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                    "logical prompt measurement");
            }
            let before = breakdown.contribution_counts();
            let embedded_base = embedded_base_index == Some(index);
            if !breakdown.record_tool_result(
                (index, item), &serialized_item, &origins, retained_tokens.as_ref(),
                embedded_base, checkpoint,
            )? {
                breakdown.record_response_item(
                    item, &serialized_item, sidecar, aligned, embedded_base, checkpoint,
                )?;
            }
            breakdown.observe_prefix_item(index, before);
        }
        // The array envelope grows with the item count. Keep its bytes in the
        // injected category for reconciliation, but leave it out of the
        // category hash: hashing it flipped fixed-prefix reuse eligibility on
        // every request that merely appended history.
        breakdown.record_overhead_unhashed(
            PromptContextCategory::OtherInjected,
            sequence_envelope_bytes(items.len()),
        );
        checkpoint()?;
        Ok(breakdown)
    }

    /// Measures response items from the bytes emitted by the transport
    /// serializer. The sidecar's aligned provenance was established while the
    /// prompt was assembled, so the diagnostic path does not serialize items
    /// again merely to recover category identities.
    pub fn from_serialized_response_items(
        items: &[ResponseItem],
        serialized_items: &[&RawValue],
        sidecar: &PromptProvenanceSidecar,
        embedded_base_index: Option<usize>,
    ) -> serde_json::Result<Self> {
        Self::from_serialized_response_items_with_checkpoint(
            items,
            serialized_items,
            sidecar,
            embedded_base_index,
            &|| Ok(()),
        )
    }

    pub fn from_serialized_response_items_with_checkpoint(
        items: &[impl Borrow<ResponseItem>],
        serialized_items: &[&RawValue],
        sidecar: &PromptProvenanceSidecar,
        embedded_base_index: Option<usize>,
        checkpoint: &impl Fn() -> serde_json::Result<()>,
    ) -> serde_json::Result<Self> {
        let slices = serialized_items.iter().map(|item| {
            checkpoint()?;
            Ok(item.get().as_bytes())
        }).collect::<serde_json::Result<Vec<_>>>()?;
        Self::from_serialized_response_slices_with_checkpoint(
            items, &slices, sidecar, embedded_base_index, checkpoint,
        )
    }

    pub fn from_serialized_response_slices_with_checkpoint(
        items: &[impl Borrow<ResponseItem>],
        serialized_items: &[&[u8]],
        sidecar: &PromptProvenanceSidecar,
        embedded_base_index: Option<usize>,
        checkpoint: &impl Fn() -> serde_json::Result<()>,
    ) -> serde_json::Result<Self> {
        checkpoint()?;
        if items.len() != serialized_items.len() {
            return Err(serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "serialized request input does not match logical input",
            )));
        }
        let aligned_offset = items.len().saturating_sub(sidecar.aligned_items.len);
        let aligned = sidecar.aligned_items_with_offset(aligned_offset);
        let mut breakdown = Self::default();
        let origins = Self::tool_origins(items, checkpoint)?;
        let retained_tokens = RetainedToolResultTokenLookup::new(sidecar, checkpoint)?;
        for (index, ((item, raw_item), aligned)) in
            items.iter().zip(serialized_items).zip(aligned).enumerate()
        {
            checkpoint()?;
            let item = item.borrow();
            let serialized_item = *raw_item;
            let before = breakdown.contribution_counts();
            let embedded_base = embedded_base_index == Some(index);
            if !breakdown.record_tool_result(
                (index, item), serialized_item, &origins, retained_tokens.as_ref(),
                embedded_base, checkpoint,
            )? {
                breakdown.record_response_item(
                    item, serialized_item, sidecar, aligned, embedded_base, checkpoint,
                )?;
            }
            breakdown.observe_prefix_item(index, before);
        }
        breakdown.record_overhead_unhashed(
            PromptContextCategory::OtherInjected,
            sequence_envelope_bytes(items.len()),
        );
        checkpoint()?;
        Ok(breakdown)
    }

    fn contribution_counts(&self) -> (usize, usize) {
        (self.fixed_contribution_count, self.contribution_count)
    }

    /// Extends the fixed prefix through the leading run of items whose every
    /// contribution is a fixed-prefix category; the first other item closes it.
    fn observe_prefix_item(&mut self, index: usize, (fixed_before, total_before): (usize, usize)) {
        if self.prefix_closed {
            return;
        }
        let fixed = self.fixed_contribution_count - fixed_before;
        let total = self.contribution_count - total_before;
        if fixed > 0 && fixed == total {
            self.fixed_prefix_item_count = index + 1;
        } else {
            self.prefix_closed = true;
        }
    }

    pub fn record_serialized(&mut self, category: PromptContextCategory, serialized: &[u8]) {
        let result = self.record_serialized_with_checkpoint(category, serialized, &|| Ok(()));
        debug_assert!(result.is_ok());
    }

    fn record_serialized_with_checkpoint(
        &mut self,
        category: PromptContextCategory,
        serialized: &[u8],
        checkpoint: &impl Fn() -> serde_json::Result<()>,
    ) -> serde_json::Result<()> {
        let serialized_bytes = u64::try_from(serialized.len()).unwrap_or(u64::MAX);
        let estimated_tokens = content_aware_serialized_tokens_with_checkpoint(serialized, checkpoint)?;
        self.record(category, serialized_bytes, estimated_tokens, serialized, checkpoint)
    }

    pub fn bytes(&self, category: PromptContextCategory) -> u64 {
        self.categories
            .get(&category)
            .map_or(0, |entry| entry.serialized_bytes)
    }

    pub fn estimated_tokens(&self, category: PromptContextCategory) -> u64 {
        self.categories
            .get(&category)
            .map_or(0, |entry| entry.estimated_tokens)
    }

    pub fn record_sequence_envelope(
        &mut self,
        category: PromptContextCategory,
        item_count: usize,
        stable_source: &[u8],
    ) {
        self.record_overhead(category, sequence_envelope_bytes(item_count), stable_source);
    }

    pub fn total_bytes(&self) -> u64 {
        self.categories.values().fold(0_u64, |total, entry| {
            total.saturating_add(entry.serialized_bytes)
        })
    }

    pub fn measurements(&self) -> Vec<PromptContextMeasurement> {
        PromptContextCategory::ALL
            .into_iter()
            .map(|category| {
                let (serialized_bytes, estimated_tokens, hash) =
                    if let Some(entry) = self.categories.get(&category) {
                        let digest: [u8; 32] = entry.hasher.clone().finalize().into();
                        (entry.serialized_bytes, entry.estimated_tokens, digest)
                    } else {
                        let digest: [u8; 32] =
                            CategoryAccumulator::new(category).hasher.finalize().into();
                        (0, 0, digest)
                    };
                PromptContextMeasurement {
                    category: category.as_str(),
                    serialized_bytes,
                    estimated_tokens,
                    sha256: hex_hash(&hash),
                    unchanged_from_previous_request: false,
                    hash,
                }
            })
            .collect()
    }

    fn record_response_item(
        &mut self,
        item: &ResponseItem,
        serialized_item: &[u8],
        sidecar: &PromptProvenanceSidecar,
        provenance: Option<&PromptItemProvenance>,
        embedded_base: bool,
        checkpoint: &impl Fn() -> serde_json::Result<()>,
    ) -> serde_json::Result<()> {
        let record_whole_item = |this: &mut Self, category| {
            this.record_serialized_with_checkpoint(category, serialized_item, checkpoint)
        };
        if embedded_base {
            return record_whole_item(self, PromptContextCategory::BaseSystem);
        }
        if matches!(item, ResponseItem::AdditionalTools { .. }) {
            return record_whole_item(self, PromptContextCategory::ToolSchemas);
        }
        if contains_discovered_tool_schemas(item) {
            return record_whole_item(self, PromptContextCategory::DiscoveredToolSchemas);
        }
        let ResponseItem::Message { role, content, .. } = item else {
            return record_whole_item(self, PromptContextCategory::History);
        };
        let recovery_fingerprint = if provenance.is_none()
            && (sidecar.current_input_fingerprint.is_some()
                || !sidecar.contributions_by_item.is_empty()
                || sidecar.exact_contributions.is_some())
        {
            response_item_fingerprint_with_checkpoint(item, checkpoint)?
        } else {
            None
        };
        let current_input = provenance.map_or_else(
            || sidecar.current_turn_id.as_deref().map_or_else(
                || recovery_fingerprint.is_some() && recovery_fingerprint == sidecar.current_input_fingerprint,
                |turn| item.turn_id() == Some(turn),
            ),
            |value| value.current_input,
        );
        let fallback = if role == "user" && current_input {
            PromptContextCategory::TaskInput
        } else if role == "developer" {
            PromptContextCategory::OtherInjected
        } else {
            PromptContextCategory::History
        };
        let hints = provenance
            .map(PromptItemProvenance::categories)
            .or_else(|| sidecar.contributions_for_fingerprint(recovery_fingerprint?));
        let categories = (0..content.len()).map(|index| {
            hints.and_then(|values| values.get(index).copied().flatten())
                .unwrap_or(fallback)
        });
        let first = categories.clone().next().unwrap_or(fallback);
        let mut mixed = false;
        for category in categories.clone() {
            checkpoint()?;
            if category != first {
                mixed = true;
                break;
            }
        }
        if !mixed {
            return record_whole_item(self, first);
        }

        let mut content_bytes = 0_u64;
        let raw_content = message_content_slices(serialized_item, checkpoint)?;
        if raw_content.len() != content.len() {
            return Err(invalid_measured_message("serialized message content does not match logical content"));
        }
        for (bytes, category) in raw_content.into_iter().zip(categories) {
            checkpoint()?;
            content_bytes =
                content_bytes.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
            self.record_serialized_with_checkpoint(category, bytes, checkpoint)?;
        }
        // Category hashes attribute content; ordered per-item wire digests
        // independently compare the actual envelope and request order.
        self.record_overhead(
            PromptContextCategory::OtherInjected,
            u64::try_from(serialized_item.len())
                .unwrap_or(u64::MAX)
                .saturating_sub(content_bytes),
            b"mixed_message_envelope",
        );
        Ok(())
    }

    fn record_overhead(
        &mut self,
        category: PromptContextCategory,
        serialized_bytes: u64,
        stable_source: &[u8],
    ) {
        if serialized_bytes == 0 {
            return;
        }
        self.record(
            category,
            serialized_bytes,
            serialized_bytes.saturating_add(3) / 4,
            stable_source,
            &|| Ok(()),
        ).unwrap_or_else(|error| panic!("the overhead checkpoint cannot fail: {error:?}"));
    }

    /// Charges envelope bytes to a category without contributing to its
    /// identity hash, so item-count-dependent overhead cannot make an
    /// otherwise unchanged category look changed.
    fn record_overhead_unhashed(&mut self, category: PromptContextCategory, serialized_bytes: u64) {
        if serialized_bytes == 0 {
            return;
        }
        let entry = self
            .categories
            .entry(category)
            .or_insert_with(|| CategoryAccumulator::new(category));
        entry.serialized_bytes = entry.serialized_bytes.saturating_add(serialized_bytes);
        entry.estimated_tokens = entry
            .estimated_tokens
            .saturating_add(serialized_bytes.saturating_add(3) / 4);
    }

    fn record(
        &mut self,
        category: PromptContextCategory,
        serialized_bytes: u64,
        estimated_tokens: u64,
        stable_source: &[u8],
        checkpoint: &impl Fn() -> serde_json::Result<()>,
    ) -> serde_json::Result<()> {
        self.contribution_count += 1;
        if PromptContextCategory::FIXED_PREFIX.contains(&category) {
            self.fixed_contribution_count += 1;
        }
        let entry = self
            .categories
            .entry(category)
            .or_insert_with(|| CategoryAccumulator::new(category));
        entry.serialized_bytes = entry.serialized_bytes.saturating_add(serialized_bytes);
        entry.estimated_tokens = entry.estimated_tokens.saturating_add(estimated_tokens);
        entry.hasher.update(serialized_bytes.to_be_bytes());
        checkpointed_hash_update(&mut entry.hasher, stable_source, checkpoint)
    }
}

fn contains_discovered_tool_schemas(item: &ResponseItem) -> bool {
    // Retired discovery receipts are history, not callable definitions. Keep
    // definitions separate from the request-level schema prefix so appending a
    // search result cannot falsely invalidate that unchanged prefix.
    matches!(item, ResponseItem::ToolSearchOutput { tools, .. }
        if tools.iter().any(|tool|
            codex_tools::LoadableToolSpec::callable_names_from_value(tool).is_some()))
}

fn hex_hash(hash: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(64);
    for byte in hash {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}
