use crate::digest_writer::DigestWriter;
use crate::stable_context::StableContextKind;
use crate::stable_context::StableContextManifest;
use codex_otel::ModelToolResultTelemetry;
use codex_protocol::ResponseItemId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use codex_utils_output_truncation::approx_token_count;
use codex_utils_output_truncation::model_token_count;
use serde::Deserialize;
use serde::Serialize;
use serde_json::value::RawValue;
use sha2::Digest;
use sha2::Sha256;
use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;

const CATEGORY_HASH_DOMAIN: &[u8] = b"codex.prompt-context-category.v1";
// These identities live only in the in-memory sidecar. One JSON message follows
// the domain, so no length prefix or serialized buffer is needed.
const RESPONSE_ITEM_FINGERPRINT_DOMAIN: &[u8] = b"codex.prompt-response-item.v2";

/// byte_div_4_image_budget_v1: retain JSON envelopes and text, replace image
/// URLs with empty strings and add the history owner's detail-aware image
/// estimate. Transport byte counts and hashes always use the original bytes.
pub fn content_aware_serialized_tokens(serialized: &[u8]) -> u64 {
    let ordinary = || u64::try_from(approx_token_count(
        std::str::from_utf8(serialized).unwrap_or_default())).unwrap_or(u64::MAX);
    if !serialized.windows(b"\"input_image\"".len()).any(|part| part == b"\"input_image\"") {
        return ordinary();
    }
    fn strip_images(value: &mut serde_json::Value) -> u64 {
        match value {
            serde_json::Value::Array(items) => items.iter_mut().fold(0u64, |sum, item|
                sum.saturating_add(strip_images(item))),
            serde_json::Value::Object(object) => {
                if object.get("type").and_then(serde_json::Value::as_str) == Some("input_image") {
                    let detail = object.get("detail").cloned()
                        .and_then(|detail| serde_json::from_value(detail).ok());
                    if let Some(url) = object.get_mut("image_url")
                        && let Some(text) = url.as_str()
                    {
                        let bytes = crate::context_manager::estimate_image_bytes(text, detail);
                        *url = serde_json::Value::String(String::new());
                        return (bytes.max(0) as u64).div_ceil(4);
                    }
                    return 0;
                }
                // Only actual request/content envelopes, never schema examples
                // or a tool's argument JSON, can confer modality semantics.
                let kind = object.get("type").and_then(serde_json::Value::as_str);
                let fields: &[&str] = match kind {
                    Some("message") => &["content"],
                    Some("function_call_output" | "custom_tool_call_output") => &["output"],
                    None if object.contains_key("input") => &["input"],
                    _ => &[],
                };
                fields.iter().fold(0u64, |sum, key| sum.saturating_add(
                    object.get_mut(*key).map_or(0, strip_images)))
            }
            _ => 0,
        }
    }
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(serialized) else {
        return ordinary();
    };
    let images = strip_images(&mut value);
    if images == 0 { return ordinary(); }
    (approx_token_count(&value.to_string()) as u64).saturating_add(images)
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum PromptContextCategory {
    BaseSystem,
    ToolSchemas,
    DiscoveredToolSchemas,
    Repository,
    AgentRole,
    Skills,
    SkillCatalog,
    Plugins,
    PluginCatalog,
    AppDesktop,
    Collaboration,
    EnvironmentPermissions,
    TaskInput,
    History,
    /// Client-executed tool results returned to the model (command output,
    /// file bodies, MCP results). Their calls and other items stay `History`.
    ToolOutputs,
    OtherInjected,
}

impl PromptContextCategory {
    pub const ALL: [Self; 16] = [
        Self::BaseSystem,
        Self::ToolSchemas,
        Self::DiscoveredToolSchemas,
        Self::Repository,
        Self::AgentRole,
        Self::Skills,
        Self::SkillCatalog,
        Self::Plugins,
        Self::PluginCatalog,
        Self::AppDesktop,
        Self::Collaboration,
        Self::EnvironmentPermissions,
        Self::TaskInput,
        Self::History,
        Self::ToolOutputs,
        Self::OtherInjected,
    ];

    pub const FIXED_PREFIX: [Self; 12] = [
        Self::BaseSystem,
        Self::ToolSchemas,
        Self::Repository,
        Self::AgentRole,
        Self::Skills,
        Self::SkillCatalog,
        Self::Plugins,
        Self::PluginCatalog,
        Self::AppDesktop,
        Self::Collaboration,
        Self::EnvironmentPermissions,
        Self::OtherInjected,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BaseSystem => "base_system",
            Self::ToolSchemas => "tool_schemas",
            Self::DiscoveredToolSchemas => "discovered_tool_schemas",
            Self::Repository => "repository",
            Self::AgentRole => "agent_role",
            Self::Skills => "skills",
            Self::SkillCatalog => "skill_catalog",
            Self::Plugins => "plugins",
            Self::PluginCatalog => "plugin_catalog",
            Self::AppDesktop => "app_desktop",
            Self::Collaboration => "collaboration",
            Self::EnvironmentPermissions => "environment_permissions",
            Self::TaskInput => "task_input",
            Self::History => "history",
            Self::ToolOutputs => "tool_outputs",
            Self::OtherInjected => "other_injected",
        }
    }

    /// Context deliberately selected by the harness for the current request.
    /// This is an operational proxy, not a claim about model attention.
    /// Catalogs, generic extension text, and merely available tool schemas are
    /// excluded; schemas selected by the model are accounted for after the
    /// response completes.
    pub const fn is_producer_selected_context(self) -> bool {
        matches!(
            self,
            Self::BaseSystem
                | Self::Repository
                | Self::AgentRole
                | Self::Skills
                | Self::Plugins
                | Self::AppDesktop
                | Self::Collaboration
                | Self::EnvironmentPermissions
                | Self::TaskInput
                | Self::History
                | Self::ToolOutputs
        )
    }
}

/// Measurement-only category hints keyed by canonical response-item
/// fingerprints. The vectors preserve mixed-message contribution ordering.
type PromptContributionsByItem = Arc<BTreeMap<[u8; 32], Arc<[Option<PromptContextCategory>]>>>;

#[derive(Clone, Debug, Default)]
pub(crate) struct PromptItemProvenance {
    categories: Arc<[Option<PromptContextCategory>]>,
    exact_categories: Option<Arc<[Option<PromptContextCategory>]>>,
    current_input: bool,
}

impl PromptItemProvenance {
    fn new(categories: Vec<Option<PromptContextCategory>>, current_input: bool) -> Self {
        Self {
            categories: categories.into(),
            exact_categories: None,
            current_input,
        }
    }

    fn categories(&self) -> &[Option<PromptContextCategory>] {
        self.exact_categories.as_deref().unwrap_or(&self.categories)
    }
}

#[derive(Debug)]
enum AlignedPromptChunk {
    Items(Arc<[PromptItemProvenance]>),
    Pair { older: Arc<Self>, newer: Arc<Self> },
}

/// Keep the assembled prefix and append chunks immutable across snapshots.
/// Equal-rank chunks merge by sharing their children, not copying entries.
/// The root list and traversal stack are logarithmic in the number of appends.
#[derive(Clone, Debug, Default)]
struct AlignedPromptItems {
    base: Arc<[PromptItemProvenance]>,
    suffix: Arc<[(usize, Arc<AlignedPromptChunk>)]>,
    // Exact built-in fragments change only a few aligned positions. Keep the
    // prepared base and append chunks shared instead of flattening them.
    replacements: Option<Arc<BTreeMap<usize, PromptItemProvenance>>>,
    len: usize,
}

impl From<Vec<PromptItemProvenance>> for AlignedPromptItems {
    fn from(items: Vec<PromptItemProvenance>) -> Self {
        Self {
            len: items.len(),
            base: items.into(),
            ..Self::default()
        }
    }
}

impl AlignedPromptItems {
    fn appended(&self, items: Arc<[PromptItemProvenance]>) -> Self {
        if items.is_empty() {
            return self.clone();
        }
        let len = self.len + items.len();
        if self.len == 0 {
            return Self {
                base: items,
                len,
                ..Self::default()
            };
        }
        let mut suffix = self.suffix.to_vec();
        let mut rank = 0;
        let mut chunk = Arc::new(AlignedPromptChunk::Items(items));
        while let Some((_, older)) = suffix.pop_if(|(older_rank, _)| *older_rank == rank) {
            chunk = Arc::new(AlignedPromptChunk::Pair {
                older,
                newer: chunk,
            });
            rank += 1;
        }
        suffix.push((rank, chunk));
        Self {
            base: Arc::clone(&self.base),
            suffix: suffix.into(),
            replacements: self.replacements.clone(),
            len,
        }
    }

    fn iter(&self) -> impl Iterator<Item = &PromptItemProvenance> {
        // Readers walk aligned positions in request order. Visit each chunk
        // once, without flattening entries or descending the tree per item.
        let mut pending = self
            .suffix
            .iter()
            .rev()
            .map(|(_, chunk)| chunk.as_ref())
            .collect::<Vec<_>>();
        let suffix = std::iter::from_fn(move || {
            while let Some(chunk) = pending.pop() {
                match chunk {
                    AlignedPromptChunk::Items(items) => return Some(items.iter()),
                    AlignedPromptChunk::Pair { older, newer } => {
                        pending.push(newer.as_ref());
                        pending.push(older.as_ref());
                    }
                }
            }
            None
        });
        let mut replacements = self.replacements.iter().flat_map(|items| items.iter());
        let mut next_replacement = replacements.next();
        self.base
            .iter()
            .chain(suffix.flatten())
            .enumerate()
            .map(move |(index, provenance)| {
                if let Some((replacement_index, replacement)) = next_replacement
                    && *replacement_index == index
                {
                    next_replacement = replacements.next();
                    replacement
                } else {
                    provenance
                }
            })
    }
}

#[derive(Clone, Debug, Default)]
pub struct PromptProvenanceSidecar {
    contributions_by_item: PromptContributionsByItem,
    exact_contributions: Option<PromptContributionsByItem>,
    aligned_items: AlignedPromptItems,
    current_turn_id: Option<String>,
    current_input_fingerprint: Option<[u8; 32]>,
}

impl PromptProvenanceSidecar {
    /// Extend attribution for a normalization-safe suffix without shifting the prefix.
    pub fn with_appended_items(
        &self,
        items: &[ResponseItem],
        manifest: &StableContextManifest,
    ) -> Self {
        if items.is_empty() {
            return self.clone();
        }
        let mut suffix = Self::from_assembled_items(items, manifest);
        // A suffix never establishes a new current turn on the prefix sidecar.
        for (provenance, item) in Arc::make_mut(&mut suffix.aligned_items.base)
            .iter_mut()
            .zip(items)
        {
            if matches!(item, ResponseItem::Message { .. }) {
                provenance.current_input = self
                    .current_turn_id
                    .as_deref()
                    .is_some_and(|turn_id| item.turn_id() == Some(turn_id));
            }
        }
        let aligned_items = self.aligned_items.appended(suffix.aligned_items.base);
        // Repeating an already-attributed occurrence changes alignment, not
        // the fingerprint lookup. Only new or different lookup values merge.
        let contributions_by_item = if suffix
            .contributions_by_item
            .iter()
            .all(|(key, value)| self.contributions_by_item.get(key) == Some(value))
        {
            Arc::clone(&self.contributions_by_item)
        } else if self.contributions_by_item.is_empty() {
            suffix.contributions_by_item
        } else {
            let mut contributions_by_item = self.contributions_by_item.as_ref().clone();
            contributions_by_item.extend(
                suffix
                    .contributions_by_item
                    .iter()
                    .map(|(key, value)| (*key, Arc::clone(value))),
            );
            Arc::new(contributions_by_item)
        };
        Self {
            aligned_items,
            contributions_by_item,
            ..self.clone()
        }
    }


    pub fn from_assembled_items(
        items: &[ResponseItem],
        manifest: &StableContextManifest,
    ) -> Self {
        let mut categories_by_source = HashMap::new();
        for component in manifest
            .components()
            .iter()
            .filter(|component| component.active)
        {
            let category = category_for_stable_kind(component.kind);
            categories_by_source
                .insert((component.kind, component.identity.content_hash), category);
        }

        let current_input_index = items.iter().rposition(|item| {
            matches!(item, ResponseItem::Message { role, .. } if role == "user")
                && crate::context_manager::is_user_turn_boundary(item)
        });
        let mut contributions_by_item = BTreeMap::new();
        let mut aligned_items = Vec::with_capacity(items.len());
        let mut current_input_fingerprint = None;
        let current_turn_id = current_input_index
            .and_then(|index| items.get(index))
            .and_then(ResponseItem::turn_id);
        for (index, item) in items.iter().enumerate() {
            let ResponseItem::Message { content, .. } = item else {
                aligned_items.push(PromptItemProvenance::default());
                continue;
            };
            let mut categories = vec![None; content.len()];
            if !categories_by_source.is_empty() {
                // Bind accounting to the trusted source occurrence, including a
                // presence marker's following payload. Equal prose is not origin.
                for (range, kind, payload) in crate::stable_context::stable_content_sections(item) {
                    if let Some(category) =
                        categories_by_source.get(&(kind, category_lookup_hash(payload)))
                    {
                        for index in range {
                            categories[index] = Some(*category);
                        }
                    }
                }
            }
            let current_input = current_input_index == Some(index)
                || current_turn_id.is_some_and(|turn_id| item.turn_id() == Some(turn_id));
            let fingerprint = if prompt_item_requires_fingerprint(
                &categories,
                current_input_index == Some(index),
            ) {
                response_item_fingerprint(item)
            } else {
                None
            };
            if categories.iter().any(Option::is_some)
                && let Some(fingerprint) = fingerprint
            {
                contributions_by_item.insert(fingerprint, categories.clone().into());
            }
            if current_input_index == Some(index) {
                current_input_fingerprint = fingerprint;
            }
            aligned_items.push(PromptItemProvenance::new(categories, current_input));
        }

        Self {
            contributions_by_item: Arc::new(contributions_by_item),
            exact_contributions: None,
            aligned_items: aligned_items.into(),
            current_turn_id: current_turn_id.map(str::to_string),
            current_input_fingerprint,
        }
    }


    /// Recomputes the built-in fragment overlay for the supplied candidate set.
    /// Message positions and contents must still match the assembled sequence;
    /// tool-output compaction may change non-message items in place.
    /// If assembly supplied the same text more than once, the last category wins.
    pub fn with_exact_fragments<'a>(
        &self,
        items: &[ResponseItem],
        fragments: impl IntoIterator<Item = (&'a str, PromptContextCategory)>,
    ) -> Self {
        #[derive(Clone, Copy)]
        enum Occurrence {
            Absent,
            Unique(usize, usize),
            Duplicate,
        }
        let mut fragments = fragments
            .into_iter()
            .map(|(text, category)| (text, category, Occurrence::Absent))
            .collect::<Vec<_>>();
        if fragments.is_empty() && self.exact_contributions.is_none() {
            return self.clone();
        }

        // Uniqueness is a property of this request, not of the reused prefix:
        // a new developer occurrence can suppress an earlier exact match.
        // The scaffold supplies only a few candidates. Comparing exact strings
        // rejects unequal lengths without hashing unrelated developer bodies.
        for (item_index, item) in items.iter().enumerate() {
            if let ResponseItem::Message { role, content, .. } = item
                && role == "developer"
            {
                for (part_index, part) in content.iter().enumerate() {
                    if let ContentItem::InputText { text } = part
                        && let Some((_, _, occurrence)) = fragments
                            .iter_mut()
                            .rev()
                            .find(|(fragment, _, _)| text.as_str() == *fragment)
                    {
                        *occurrence = match *occurrence {
                            Occurrence::Absent => Occurrence::Unique(item_index, part_index),
                            Occurrence::Unique(..) | Occurrence::Duplicate => Occurrence::Duplicate,
                        };
                    }
                }
            }
        }
        let mut matches = fragments
            .into_iter()
            .filter_map(|(_, category, occurrence)| match occurrence {
                Occurrence::Unique(item_index, part_index) => {
                    Some((item_index, part_index, category))
                }
                Occurrence::Absent | Occurrence::Duplicate => None,
            })
            .collect::<Vec<_>>();
        matches.sort_unstable_by_key(|&(item_index, part_index, _)| (item_index, part_index));

        let mut attributed = self.clone();
        let had_exact = attributed.exact_contributions.take().is_some();
        if self.aligned_items.len != items.len() || had_exact {
            // Drop the prior exact overlay without removing stable or explicit
            // categories. Recover base hints for an unaligned tail.
            attributed.aligned_items = items
                .iter()
                .zip(self.aligned_items_with_offset(0))
                .map(|(item, aligned)| {
                    let ResponseItem::Message { content, .. } = item else {
                        return PromptItemProvenance::default();
                    };
                    if let Some(aligned) = aligned {
                        let mut provenance = aligned.clone();
                        provenance.exact_categories = None;
                        provenance
                    } else {
                        PromptItemProvenance {
                            categories: self
                                .base_contributions(item)
                                .cloned()
                                .unwrap_or_else(|| vec![None; content.len()].into()),
                            exact_categories: None,
                            current_input: self.is_current_input(item),
                        }
                    }
                })
                .collect::<Vec<_>>()
                .into();
        }
        if matches.is_empty() {
            return attributed;
        }

        let original_alignment = attributed.aligned_items.clone();
        let mut aligned = original_alignment.iter().enumerate();
        let replacements = Arc::make_mut(
            attributed
                .aligned_items
                .replacements
                .get_or_insert_with(Arc::default),
        );
        let mut exact_contributions = BTreeMap::new();
        for group in matches.chunk_by(|left, right| left.0 == right.0) {
            let item_index = group[0].0;
            let mut provenance = aligned
                .find(|(index, _)| *index == item_index)
                .map(|(_, provenance)| provenance.clone())
                .expect("exact fragment position is aligned");
            let mut exact_categories = Arc::clone(&provenance.categories);
            let categories = Arc::make_mut(&mut exact_categories);
            for &(_, part_index, category) in group {
                categories[part_index] = Some(category);
            }
            if let Some(fingerprint) = response_item_fingerprint(&items[item_index]) {
                exact_contributions.insert(fingerprint, Arc::clone(&exact_categories));
            }
            provenance.exact_categories = Some(exact_categories);
            replacements.insert(item_index, provenance);
        }
        attributed.exact_contributions = Some(Arc::new(exact_contributions));
        attributed
    }

    /// Assigns one already-rendered response item to a category without
    /// matching equal text in any other item. The assembled sequence must be
    /// an unchanged suffix of `items`, optionally preceded by transport context.
    pub fn with_response_item_category(
        &self,
        items: &[ResponseItem],
        index: usize,
        category: PromptContextCategory,
    ) -> Self {
        let Some(item @ ResponseItem::Message { content, .. }) = items.get(index) else {
            return self.clone();
        };
        let offset = items.len().saturating_sub(self.aligned_items.len);
        let mut aligned_items = vec![PromptItemProvenance::default(); offset];
        aligned_items.extend(self.aligned_items.iter().cloned());
        let Some(aligned) = aligned_items.get_mut(index) else {
            return self.clone();
        };
        aligned.categories = vec![Some(category); content.len()].into();
        aligned.exact_categories = None;
        let mut contributions_by_item = Arc::clone(&self.contributions_by_item);
        let mut exact_contributions = self.exact_contributions.clone();
        if let Some(fingerprint) = response_item_fingerprint(item) {
            Arc::make_mut(&mut contributions_by_item)
                .insert(fingerprint, Arc::clone(&aligned.categories));
            if let Some(exact) = &mut exact_contributions
                && exact.contains_key(&fingerprint)
            {
                Arc::make_mut(exact).remove(&fingerprint);
            }
        }
        Self {
            contributions_by_item,
            exact_contributions,
            aligned_items: aligned_items.into(),
            current_turn_id: self.current_turn_id.clone(),
            current_input_fingerprint: self.current_input_fingerprint,
        }
    }

    // Missing alignment must stay distinct from an aligned default entry:
    // logical measurement can use fingerprints only for the former.
    fn aligned_items_with_offset(
        &self,
        offset: usize,
    ) -> impl Iterator<Item = Option<&PromptItemProvenance>> {
        std::iter::repeat_n(None, offset)
            .chain(self.aligned_items.iter().map(Some))
            .chain(std::iter::repeat(None))
    }

    /// Rebuild alignment only when transport fallback replay changes the
    /// assembled sequence. Canonical fingerprints are recovery hints here;
    /// ordinary requests retain occurrence-specific aligned attribution.
    pub fn for_reprojected_items(
        &self,
        original: &[ResponseItem],
        items: &[impl Borrow<ResponseItem>],
    ) -> Self {
        if self.aligned_items.len == 0 {
            return Self {
                aligned_items: vec![PromptItemProvenance::default(); items.len()].into(),
                ..self.clone()
            };
        }
        // Fallback projection retains the order of equal messages. Carry each occurrence's
        // aligned metadata from the actual source sequence, never a category per text value.
        let offset = original.len().saturating_sub(self.aligned_items.len);
        let mut origins = HashMap::<_, Vec<PromptItemProvenance>>::new();
        for (item, aligned) in original.iter().zip(self.aligned_items_with_offset(offset)) {
            if let Some(fingerprint) = response_item_fingerprint(item) {
                let provenance = aligned.cloned().unwrap_or_default();
                origins.entry(fingerprint).or_default().push(provenance);
            }
        }
        let fingerprints = items
            .iter()
            .map(Borrow::borrow)
            .map(response_item_fingerprint)
            .collect::<Vec<_>>();
        let mut counts = HashMap::<_, usize>::new();
        for fingerprint in fingerprints.iter().flatten() {
            *counts.entry(*fingerprint).or_default() += 1;
        }
        let mut used = HashMap::<_, usize>::new();
        let aligned_items = fingerprints
            .into_iter()
            .map(|fingerprint| {
                let Some(fingerprint) = fingerprint else {
                    return PromptItemProvenance::default();
                };
                let Some(matches) = origins.get(&fingerprint) else {
                    return PromptItemProvenance::default();
                };
                // If projection removed or added an indistinguishable occurrence, provenance is
                // unresolved. Do not turn an older identical user request into current input.
                if counts.get(&fingerprint) != Some(&matches.len()) {
                    return PromptItemProvenance::default();
                }
                let index = used.entry(fingerprint).or_default();
                let provenance = matches[*index].clone();
                *index += 1;
                provenance
            })
            .collect::<Vec<_>>();
        Self {
            aligned_items: aligned_items.into(),
            ..self.clone()
        }
    }

    /// Re-align provenance to a dispatch that sends whole items out of their
    /// logical order. `items` is the sent sequence and `logical_positions[i]`
    /// is the position of `items[i]` in the logical sequence this sidecar
    /// aligns as a suffix. Each aligned occurrence keeps its own provenance;
    /// an unaligned message keeps fingerprint and current-input recovery, as
    /// in `with_exact_fragments`.
    pub fn for_sent_order(
        &self,
        items: &[impl Borrow<ResponseItem>],
        logical_positions: &[usize],
    ) -> Self {
        if items.len() != logical_positions.len() || self.aligned_items.len == 0 {
            // Without alignment every item is recovered by fingerprint, which
            // does not depend on order.
            return self.clone();
        }
        let offset = items.len().saturating_sub(self.aligned_items.len);
        let logical = self
            .aligned_items_with_offset(offset)
            .take(items.len())
            .collect::<Vec<_>>();
        let aligned_items = items
            .iter()
            .zip(logical_positions)
            .map(|(item, &position)| {
                let item = item.borrow();
                if let Some(aligned) = logical.get(position).copied().flatten() {
                    return aligned.clone();
                }
                let ResponseItem::Message { content, .. } = item else {
                    return PromptItemProvenance::default();
                };
                let fingerprint = if self.contributions_by_item.is_empty()
                    && self.exact_contributions.is_none()
                {
                    None
                } else {
                    response_item_fingerprint(item)
                };
                PromptItemProvenance {
                    categories: fingerprint
                        .and_then(|key| self.contributions_by_item.get(&key).cloned())
                        .unwrap_or_else(|| vec![None; content.len()].into()),
                    exact_categories: fingerprint.and_then(|key| {
                        self.exact_contributions.as_ref()?.get(&key).cloned()
                    }),
                    current_input: self.is_current_input(item),
                }
            })
            .collect::<Vec<_>>();
        Self {
            aligned_items: aligned_items.into(),
            ..self.clone()
        }
    }

    fn base_contributions(&self, item: &ResponseItem) -> Option<&Arc<[Option<PromptContextCategory>]>> {
        if self.contributions_by_item.is_empty() {
            return None;
        }
        self.contributions_by_item.get(&response_item_fingerprint(item)?)
    }

    fn contributions(&self, item: &ResponseItem) -> Option<&[Option<PromptContextCategory>]> {
        if self.contributions_by_item.is_empty() && self.exact_contributions.is_none() {
            return None;
        }
        let fingerprint = response_item_fingerprint(item)?;
        self.exact_contributions
            .as_ref()
            .and_then(|exact| exact.get(&fingerprint))
            .or_else(|| self.contributions_by_item.get(&fingerprint))
            .map(AsRef::as_ref)
    }

    fn is_current_input(&self, item: &ResponseItem) -> bool {
        if let Some(current_turn_id) = self.current_turn_id.as_deref() {
            return item.turn_id() == Some(current_turn_id);
        }
        let Some(expected) = self.current_input_fingerprint else {
            return false;
        };
        response_item_fingerprint(item).is_some_and(|actual| expected == actual)
    }
}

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

struct CheckpointJsonWriter<'a, F> {
    bytes: Vec<u8>,
    checkpoint: &'a F,
}

impl<F: Fn() -> serde_json::Result<()>> std::io::Write for CheckpointJsonWriter<'_, F> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        for chunk in bytes.chunks(64 * 1024) {
            (self.checkpoint)().map_err(std::io::Error::other)?;
            self.bytes.extend_from_slice(chunk);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        (self.checkpoint)().map_err(std::io::Error::other)
    }
}

impl PromptContextBreakdown {
    fn tool_origins<'a>(
        items: &'a [impl Borrow<ResponseItem>],
        checkpoint: &impl Fn() -> serde_json::Result<()>,
    ) -> serde_json::Result<HashMap<&'a str, Option<(&'a str, Option<&'a str>)>>> {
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
        let mut breakdown = Self::default();
        let origins = Self::tool_origins(items, checkpoint)?;
        let aligned_offset = items.len().saturating_sub(sidecar.aligned_items.len);
        let aligned = sidecar.aligned_items_with_offset(aligned_offset);
        for (index, (item, aligned)) in items.iter().zip(aligned).enumerate() {
            checkpoint()?;
            let item = item.borrow();
            let serialization_started = (matches!(item,
                ResponseItem::FunctionCallOutput { .. } | ResponseItem::CustomToolCallOutput { .. })
                && tracing::enabled!(target: "codex.prompt_measurement", tracing::Level::DEBUG))
                .then(std::time::Instant::now);
            let mut writer = CheckpointJsonWriter {
                bytes: Vec::new(),
                checkpoint,
            };
            serde_json::to_writer(&mut writer, item)?;
            let serialized_item = writer.bytes;
            if let Some(started) = serialization_started {
                tracing::debug!(target: "codex.prompt_measurement",
                    measurement_phase = "tool_result_serialization", input_index = index,
                    serialized_bytes = serialized_item.len() as u64,
                    elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                    "logical prompt measurement");
            }
            let before = breakdown.contribution_counts();
            let embedded_base = embedded_base_index == Some(index);
            if !breakdown.record_tool_result(index, item, &serialized_item, &origins, embedded_base) {
                breakdown.record_response_item(
                    item,
                    &serialized_item,
                    None,
                    sidecar,
                    aligned,
                    embedded_base,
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
        for (index, ((item, raw_item), aligned)) in
            items.iter().zip(serialized_items).zip(aligned).enumerate()
        {
            checkpoint()?;
            let item = item.borrow();
            let serialized_item = raw_item.get().as_bytes();
            let before = breakdown.contribution_counts();
            let embedded_base = embedded_base_index == Some(index);
            if !breakdown.record_tool_result(index, item, serialized_item, &origins, embedded_base) {
                breakdown.record_response_item(
                    item,
                    serialized_item,
                    Some(*raw_item),
                    sidecar,
                    aligned,
                    embedded_base,
                )?;
            }
            breakdown.observe_prefix_item(index, before);
        }
        breakdown.record_overhead_unhashed(
            PromptContextCategory::OtherInjected,
            sequence_envelope_bytes(items.len()),
        );
        Ok(breakdown)
    }

    fn record_tool_result(
        &mut self,
        input_index: usize,
        item: &ResponseItem,
        serialized: &[u8],
        origins: &HashMap<&str, Option<(&str, Option<&str>)>>,
        embedded_base: bool,
    ) -> bool {
        let (kind, call_id, output) = match item {
            ResponseItem::FunctionCallOutput { call_id, output, .. } =>
                ("function_call_output", call_id, output),
            ResponseItem::CustomToolCallOutput { call_id, output, .. } =>
                ("custom_tool_call_output", call_id, output),
            _ => return false,
        };
        let text_only = match &output.body {
            FunctionCallOutputBody::Text(_) => true,
            FunctionCallOutputBody::ContentItems(items) => items.iter().all(|item|
                matches!(item, FunctionCallOutputContentItem::InputText { .. })),
        };
        // Hashes identify the actual projected representation, not its original
        // artifact. Retries and later history inclusions each retain a record.
        let started = tracing::enabled!(target: "codex.prompt_measurement", tracing::Level::DEBUG)
            .then(std::time::Instant::now);
        let representation_hash = Sha256::digest(serialized).into();
        let hash_elapsed_ns = started.map(|started| started.elapsed().as_nanos());
        let attribution = ModelToolResultTelemetry {
            input_index,
            kind,
            tool_name: origins.get(call_id.as_str()).copied().flatten()
                .map(|(name, _)| name.to_owned()),
            tool_namespace: origins.get(call_id.as_str()).copied().flatten()
                .and_then(|(_, namespace)| namespace.map(str::to_owned)),
            call_id_sha256: hex_hash(&Sha256::digest(call_id.as_bytes()).into()),
            representation_sha256: hex_hash(&representation_hash),
            serialized_bytes: u64::try_from(serialized.len()).unwrap_or(u64::MAX),
            estimated_tokens: content_aware_serialized_tokens(serialized),
            tokenizer_estimate: text_only.then(|| cached_tool_result_tokens(serialized, representation_hash)),
        };
        if let Some(started) = started {
            tracing::debug!(target: "codex.prompt_measurement",
                measurement_phase = "tool_result_attribution", input_index,
                serialized_bytes = attribution.serialized_bytes,
                representation_sha256 = attribution.representation_sha256.as_str(),
                hash_elapsed_ns = u64::try_from(hash_elapsed_ns.unwrap_or_default()).unwrap_or(u64::MAX),
                elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                "logical prompt measurement");
        }
        self.record(
            if embedded_base {
                PromptContextCategory::BaseSystem
            } else {
                PromptContextCategory::ToolOutputs
            },
            attribution.serialized_bytes,
            attribution.estimated_tokens,
            serialized,
        );
        self.tool_result_attribution.push(attribution);
        true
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
        let serialized_bytes = u64::try_from(serialized.len()).unwrap_or(u64::MAX);
        let estimated_tokens = content_aware_serialized_tokens(serialized);
        self.record(category, serialized_bytes, estimated_tokens, serialized);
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
        raw_item: Option<&RawValue>,
        sidecar: &PromptProvenanceSidecar,
        provenance: Option<&PromptItemProvenance>,
        embedded_base: bool,
    ) -> serde_json::Result<()> {
        if embedded_base {
            self.record_serialized(PromptContextCategory::BaseSystem, serialized_item);
            return Ok(());
        }
        if matches!(item, ResponseItem::AdditionalTools { .. }) {
            self.record_serialized(PromptContextCategory::ToolSchemas, serialized_item);
            return Ok(());
        }
        if contains_discovered_tool_schemas(item) {
            self.record_serialized(PromptContextCategory::DiscoveredToolSchemas, serialized_item);
            return Ok(());
        }
        let ResponseItem::Message { role, content, .. } = item else {
            self.record_serialized(PromptContextCategory::History, serialized_item);
            return Ok(());
        };
        let fallback = if role == "user"
            && provenance.map_or_else(|| sidecar.is_current_input(item), |value| value.current_input)
        {
            PromptContextCategory::TaskInput
        } else if role == "developer" {
            PromptContextCategory::OtherInjected
        } else {
            PromptContextCategory::History
        };
        let hints = provenance
            .map(PromptItemProvenance::categories)
            .or_else(|| sidecar.contributions(item));
        let categories = (0..content.len()).map(|index| {
            hints.and_then(|values| values.get(index).copied().flatten())
                .unwrap_or(fallback)
        });
        let first = categories.clone().next().unwrap_or(fallback);
        if categories.clone().all(|category| category == first) {
            self.record_serialized(first, serialized_item);
            return Ok(());
        }

        let mut content_bytes = 0_u64;
        if let Some(raw_item) = raw_item {
            #[derive(Deserialize)]
            struct RawMessage<'a> {
                #[serde(borrow)]
                content: Vec<&'a RawValue>,
            }

            let raw_message: RawMessage<'_> = serde_json::from_str(raw_item.get())?;
            if raw_message.content.len() != content.len() {
                return Err(serde_json::Error::io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "serialized message content does not match logical content",
                )));
            }
            for (part, category) in raw_message.content.into_iter().zip(categories) {
                let bytes = part.get().as_bytes();
                content_bytes = content_bytes
                    .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
                self.record_serialized(category, bytes);
            }
        } else {
            for (part, category) in content.iter().zip(categories) {
                let bytes = serde_json::to_vec(part)?;
                content_bytes = content_bytes
                    .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
                self.record_serialized(category, &bytes);
            }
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
        );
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
    ) {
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
        entry.hasher.update(stable_source);
    }
}

fn sequence_envelope_bytes(item_count: usize) -> u64 {
    let separators = item_count.saturating_sub(1);
    u64::try_from(2_usize.saturating_add(separators)).unwrap_or(u64::MAX)
}

fn contains_discovered_tool_schemas(item: &ResponseItem) -> bool {
    // Retired discovery receipts are history, not callable definitions. Keep
    // definitions separate from the request-level schema prefix so appending a
    // search result cannot falsely invalidate that unchanged prefix.
    matches!(item, ResponseItem::ToolSearchOutput { tools, .. }
        if tools.iter().any(|tool|
            codex_tools::LoadableToolSpec::callable_names_from_value(tool).is_some()))
}

fn response_item_fingerprint(item: &ResponseItem) -> Option<[u8; 32]> {
    // Only messages have provenance contributions. Borrow their serialized
    // fields while excluding provider-specific turn metadata from identity.
    #[derive(Serialize)]
    struct MessageIdentity<'a> {
        #[serde(rename = "type")]
        kind: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<&'a ResponseItemId>,
        role: &'a str,
        content: &'a [ContentItem],
        #[serde(skip_serializing_if = "Option::is_none")]
        phase: Option<&'a MessagePhase>,
    }

    let ResponseItem::Message {
        id,
        role,
        content,
        phase,
        internal_chat_message_metadata_passthrough: _,
    } = item
    else {
        return None;
    };
    let mut hasher = Sha256::new();
    hasher.update(RESPONSE_ITEM_FINGERPRINT_DOMAIN);
    serde_json::to_writer(
        DigestWriter(&mut hasher),
        &MessageIdentity {
            kind: "message",
            id: id.as_ref(),
            role,
            content,
            phase: phase.as_ref(),
        },
    )
    .ok()?;
    Some(hasher.finalize().into())
}

fn category_lookup_hash(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

fn prompt_item_requires_fingerprint(
    categories: &[Option<PromptContextCategory>],
    current_input: bool,
) -> bool {
    current_input || categories.iter().any(Option::is_some)
}

fn category_for_stable_kind(kind: StableContextKind) -> PromptContextCategory {
    match kind {
        StableContextKind::BaseModel => PromptContextCategory::BaseSystem,
        StableContextKind::ToolSchemas => PromptContextCategory::ToolSchemas,
        StableContextKind::Repository | StableContextKind::RepositoryObservation => {
            PromptContextCategory::Repository
        }
        StableContextKind::Collaboration => PromptContextCategory::Collaboration,
        StableContextKind::SkillUsage | StableContextKind::SelectedSkill => {
            PromptContextCategory::Skills
        }
        StableContextKind::SkillCatalog => PromptContextCategory::SkillCatalog,
        StableContextKind::DesktopApp | StableContextKind::AppContext => {
            PromptContextCategory::AppDesktop
        }
        StableContextKind::Plugins => PromptContextCategory::Plugins,
        StableContextKind::RecommendedPlugins => PromptContextCategory::PluginCatalog,
        StableContextKind::Environment | StableContextKind::EnvironmentPermissions => {
            PromptContextCategory::EnvironmentPermissions
        }
        StableContextKind::RootCoordinator
        | StableContextKind::MultiAgent
        | StableContextKind::MultiAgentUsageHint => PromptContextCategory::AgentRole,
        StableContextKind::RequestUserInput
        | StableContextKind::Wait
        | StableContextKind::TurnContribution
        | StableContextKind::DynamicHistory
        | StableContextKind::TaskState
        | StableContextKind::ModelSwitch
        | StableContextKind::Personality
        | StableContextKind::DeveloperInstructions => PromptContextCategory::OtherInjected,
    }
}

/// Repeated history inclusions still emit distinct attribution records, but an
/// unchanged final representation need not run BPE again. Custody is bounded;
/// exact bytes, not the hash alone, decide reuse. Never hold the cache lock
/// while tokenizing or acquire another owner lock under it.
fn cached_tool_result_tokens(serialized: &[u8], hash: [u8; 32]) -> u64 {
    const MAX_BYTES: usize = 1024 * 1024;
    const MAX_ENTRY_BYTES: usize = 64 * 1024;
    const MAX_ENTRIES: usize = 128;
    type Entry = ([u8; 32], Box<[u8]>, u64);
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::VecDeque<Entry>>> =
        std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if serialized.len() <= MAX_ENTRY_BYTES {
        let entries = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, _, tokens)) = entries.iter()
            .find(|(key, bytes, _)| *key == hash && bytes.as_ref() == serialized)
        {
            return *tokens;
        }
    }
    let tokens = u64::try_from(model_token_count(std::str::from_utf8(serialized).unwrap_or_default()))
        .unwrap_or(u64::MAX);
    if serialized.len() <= MAX_ENTRY_BYTES {
        let mut entries = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // Another request may have finished the same count while this one ran.
        if !entries.iter().any(|(key, bytes, _)| *key == hash && bytes.as_ref() == serialized) {
            let mut bytes: usize = entries.iter().map(|(_, bytes, _)| bytes.len()).sum();
            while entries.len() >= MAX_ENTRIES || bytes + serialized.len() > MAX_BYTES {
                if let Some((_, removed, _)) = entries.pop_front() { bytes -= removed.len(); }
            }
            entries.push_back((hash, serialized.into(), tokens));
        }
    }
    tokens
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


