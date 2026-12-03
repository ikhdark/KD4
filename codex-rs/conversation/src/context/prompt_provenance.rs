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
use std::sync::Mutex;
use std::sync::Weak;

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
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(serialized) else {
        return ordinary();
    };
    let images = strip_prompt_image_urls(&mut value);
    if images == 0 { return ordinary(); }
    (approx_token_count(&value.to_string()) as u64).saturating_add(images)
}

/// Replace image URLs only in recognized prompt envelopes and return the
/// detail-aware image token contribution. Used by both whole-prompt and
/// independently decoded, composable prompt fragments.
pub fn strip_prompt_image_urls(value: &mut serde_json::Value) -> u64 {
    strip_prompt_image_urls_with_checkpoint(value, &|| Ok(())).expect("the image checkpoint cannot fail")
}

fn strip_prompt_image_urls_with_checkpoint(
    value: &mut serde_json::Value,
    checkpoint: &impl Fn() -> serde_json::Result<()>,
) -> serde_json::Result<u64> {
    checkpoint()?;
    match value {
        serde_json::Value::Array(items) => {
            let mut image_tokens = 0u64;
            for item in items {
                image_tokens = image_tokens.saturating_add(strip_prompt_image_urls_with_checkpoint(item, checkpoint)?);
            }
            Ok(image_tokens)
        }
        serde_json::Value::Object(object) => {
            if object.get("type").and_then(serde_json::Value::as_str) == Some("input_image") {
                let detail = object.get("detail").cloned()
                    .and_then(|detail| serde_json::from_value(detail).ok());
                if let Some(url) = object.get_mut("image_url")
                    && let Some(text) = url.as_str()
                {
                    let bytes = crate::context_manager::ContextManager::estimate_image_bytes_with_checkpoint(text, detail, checkpoint)?;
                    *url = serde_json::Value::String(String::new());
                    return Ok((bytes.max(0) as u64).div_ceil(4));
                }
                return Ok(0);
            }
            // Only actual request/content envelopes, never schema examples
            // or a tool's argument JSON, can confer modality semantics.
            let field = match object.get("type").and_then(serde_json::Value::as_str) {
                Some("message") => "content",
                Some("function_call_output" | "custom_tool_call_output") => "output",
                None => "input",
                _ => return Ok(0),
            };
            object.get_mut(field).map_or(Ok(0), |nested| strip_prompt_image_urls_with_checkpoint(nested, checkpoint))
        }
        _ => Ok(0),
    }
}

fn content_aware_serialized_tokens_with_checkpoint(
    serialized: &[u8],
    checkpoint: &impl Fn() -> serde_json::Result<()>,
) -> serde_json::Result<u64> {
    const IMAGE_MARKER: &[u8] = b"\"input_image\"";
    let mut offset = 0;
    let mut has_image_marker = false;
    while offset < serialized.len() {
        checkpoint()?;
        let end = (offset + CHECKPOINT_BYTES + IMAGE_MARKER.len() - 1).min(serialized.len());
        if memchr::memmem::find(&serialized[offset..end], IMAGE_MARKER).is_some() {
            has_image_marker = true;
            break;
        }
        offset += CHECKPOINT_BYTES;
    }
    if has_image_marker {
        let parsed = if serialized.len() <= CHECKPOINT_BYTES {
            serde_json::from_slice::<serde_json::Value>(serialized)
        } else {
            let failure = std::cell::Cell::new(None);
            let parsed = serde_json::from_reader(CheckpointReader::new(serialized, checkpoint, &failure));
            if let Some(error) = failure.into_inner() {
                return Err(error);
            }
            parsed
        };
        match parsed {
            Ok(mut value) => {
                let images = strip_prompt_image_urls_with_checkpoint(&mut value, checkpoint)?;
                if images != 0 {
                    let mut writer = CheckpointWriter::new(ByteCounter::default(), checkpoint);
                    serde_json::to_writer(&mut writer, &value)?;
                    checkpoint()?;
                    return Ok(writer.inner.0.div_ceil(4).saturating_add(images));
                }
            }
            Err(error) if error.is_io() => return Err(error),
            Err(_) => {}
        }
    }
    // Validate UTF-8 in chunks to preserve the public estimator's fallback
    // for invalid bytes without an uninterruptible full-item scan.
    let mut tail = serialized;
    while !tail.is_empty() {
        checkpoint()?;
        let len = tail.len().min(CHECKPOINT_BYTES);
        match std::str::from_utf8(&tail[..len]) {
            Ok(_) => tail = &tail[len..],
            Err(error) if error.error_len().is_none() && len < tail.len() =>
                tail = &tail[error.valid_up_to()..],
            Err(_) => return Ok(0),
        }
    }
    Ok(u64::try_from(serialized.len().div_ceil(4)).unwrap_or(u64::MAX))
}

#[derive(Default)]
struct ByteCounter(u64);

impl std::io::Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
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

#[derive(Clone, Debug)]
struct RetainedToolResultTokens {
    items: Weak<Vec<ResponseItem>>,
    counts: Arc<Mutex<HashMap<usize, u64>>>,
}

#[derive(Clone, Debug, Default)]
pub struct PromptProvenanceSidecar {
    contributions_by_item: PromptContributionsByItem,
    exact_contributions: Option<PromptContributionsByItem>,
    aligned_items: AlignedPromptItems,
    current_turn_id: Option<String>,
    current_input_fingerprint: Option<[u8; 32]>,
    tool_result_token_source: Option<RetainedToolResultTokens>,
}

impl PromptProvenanceSidecar {
    pub(crate) fn set_tool_result_token_source(
        &mut self,
        items: Weak<Vec<ResponseItem>>,
        counts: Arc<Mutex<HashMap<usize, u64>>>,
    ) {
        self.tool_result_token_source = Some(RetainedToolResultTokens { items, counts });
    }

    pub(crate) fn inherit_tool_result_token_source(&mut self, source: &Self) {
        self.tool_result_token_source = source.tool_result_token_source.clone();
    }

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
            tool_result_token_source: None,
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
            tool_result_token_source: self.tool_result_token_source.clone(),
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
        if self.aligned_items.len == 0 {
            return self.clone();
        }
        let mut seen = vec![false; items.len()];
        let valid_order = self.aligned_items.len <= items.len()
            && items.len() == logical_positions.len()
            && logical_positions.iter().all(|&position| {
                seen.get_mut(position).is_some_and(|seen| !std::mem::replace(seen, true))
            });
        if !valid_order {
            // No positional metadata can be trusted. Allow independent
            // fingerprint or turn-ID recovery, not occurrence-bound hints.
            return Self {
                aligned_items: Default::default(),
                exact_contributions: None,
                ..self.clone()
            };
        }
        let offset = items.len() - self.aligned_items.len;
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

    fn contributions_for_fingerprint(&self, fingerprint: [u8; 32]) -> Option<&[Option<PromptContextCategory>]> {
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

const CHECKPOINT_BYTES: usize = 64 * 1024;

struct CheckpointWriter<'a, W, F> {
    inner: W,
    checkpoint: &'a F,
    remaining: usize,
}

impl<'a, W, F> CheckpointWriter<'a, W, F> {
    fn new(inner: W, checkpoint: &'a F) -> Self {
        Self { inner, checkpoint, remaining: CHECKPOINT_BYTES }
    }
}

impl<W: std::io::Write, F: Fn() -> serde_json::Result<()>> std::io::Write
    for CheckpointWriter<'_, W, F>
{
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.write_all(bytes)?;
        Ok(bytes.len())
    }

    fn write_all(&mut self, mut bytes: &[u8]) -> std::io::Result<()> {
        while !bytes.is_empty() {
            let (chunk, rest) = bytes.split_at(bytes.len().min(self.remaining));
            self.inner.write_all(chunk)?;
            self.remaining -= chunk.len();
            if self.remaining == 0 {
                (self.checkpoint)().map_err(checkpoint_write_error)?;
                self.remaining = CHECKPOINT_BYTES;
            }
            bytes = rest;
        }
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        (self.checkpoint)().map_err(checkpoint_write_error)?;
        self.inner.flush()
    }
}

fn checkpoint_write_error(error: serde_json::Error) -> std::io::Error {
    // Preserve caller interruption so an encoded-input cancellation cannot
    // be misclassified as a reason to retry with logical input.
    let kind = if error.io_error_kind() == Some(std::io::ErrorKind::Interrupted) {
        std::io::ErrorKind::Interrupted
    } else {
        std::io::ErrorKind::Other
    };
    std::io::Error::new(kind, error)
}

struct CheckpointReader<'a, F> {
    bytes: &'a [u8],
    checkpoint: &'a F,
    failure: &'a std::cell::Cell<Option<serde_json::Error>>,
    remaining: usize,
}

impl<'a, F> CheckpointReader<'a, F> {
    fn new(
        bytes: &'a [u8],
        checkpoint: &'a F,
        failure: &'a std::cell::Cell<Option<serde_json::Error>>,
    ) -> Self {
        Self { bytes, checkpoint, failure, remaining: 0 }
    }
}

impl<F: Fn() -> serde_json::Result<()>> std::io::Read for CheckpointReader<'_, F> {
    fn read(&mut self, target: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            // Read::bytes retries Interrupted. Retain the original error to
            // return it after the parser stops reading.
            if let Err(error) = (self.checkpoint)() {
                self.failure.set(Some(error));
                return Err(std::io::Error::other("prompt measurement checkpoint rejected"));
            }
            self.remaining = CHECKPOINT_BYTES;
        }
        let count = target.len().min(self.remaining).min(self.bytes.len());
        let (chunk, rest) = self.bytes.split_at(count);
        target[..count].copy_from_slice(chunk);
        self.bytes = rest;
        self.remaining -= count;
        Ok(count)
    }
}

fn checkpointed_hash_update(
    hasher: &mut Sha256,
    bytes: &[u8],
    checkpoint: &impl Fn() -> serde_json::Result<()>,
) -> serde_json::Result<()> {
    for chunk in bytes.chunks(CHECKPOINT_BYTES) {
        checkpoint()?;
        hasher.update(chunk);
    }
    Ok(())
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
            serde_json::to_writer(&mut writer, item)?;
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
                index, item, &serialized_item, &origins, retained_tokens.as_ref(),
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
                index, item, serialized_item, &origins, retained_tokens.as_ref(),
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

    fn record_tool_result(
        &mut self,
        input_index: usize,
        item: &ResponseItem,
        serialized: &[u8],
        origins: &HashMap<&str, Option<(&str, Option<&str>)>>,
        retained_tokens: Option<&RetainedToolResultTokenLookup<'_>>,
        embedded_base: bool,
        checkpoint: &impl Fn() -> serde_json::Result<()>,
    ) -> serde_json::Result<bool> {
        let (kind, call_id, output) = match item {
            ResponseItem::FunctionCallOutput { call_id, output, .. } =>
                ("function_call_output", call_id, output),
            ResponseItem::CustomToolCallOutput { call_id, output, .. } =>
                ("custom_tool_call_output", call_id, output),
            _ => return Ok(false),
        };
        let text_only = match &output.body {
            FunctionCallOutputBody::Text(_) => true,
            FunctionCallOutputBody::ContentItems(items) => {
                let mut text_only = true;
                for item in items {
                    checkpoint()?;
                    if !matches!(item, FunctionCallOutputContentItem::InputText { .. }) {
                        text_only = false;
                        break;
                    }
                }
                text_only
            }
        };
        // Hashes identify the actual projected representation, not its original
        // artifact. Retries and later history inclusions each retain a record.
        let started = tracing::enabled!(target: "codex.prompt_measurement", tracing::Level::DEBUG)
            .then(std::time::Instant::now);
        let mut hasher = Sha256::new();
        checkpointed_hash_update(&mut hasher, serialized, checkpoint)?;
        let representation_hash = hasher.finalize().into();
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
            estimated_tokens: content_aware_serialized_tokens_with_checkpoint(serialized, checkpoint)?,
            // Exact telemetry is optional; the synchronous tokenizer has no
            // checkpoints, so bound each new count and retain the coarse estimate.
            tokenizer_estimate: if text_only && serialized.len() <= MAX_TOOL_TOKENIZER_BYTES {
                checkpoint()?;
                let retained = match retained_tokens {
                    Some(lookup) => lookup.count(item, serialized, checkpoint)?,
                    None => None,
                };
                let tokens = retained.unwrap_or_else(|| cached_tool_result_tokens(serialized, representation_hash));
                checkpoint()?;
                Some(tokens)
            } else {
                None
            },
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
            checkpoint,
        )?;
        self.tool_result_attribution.push(attribution);
        Ok(true)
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
        ).expect("the overhead checkpoint cannot fail");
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

fn invalid_measured_message(message: &'static str) -> serde_json::Error {
    serde_json::Error::io(std::io::Error::new(std::io::ErrorKind::InvalidData, message))
}

fn message_content_slices<'a>(
    bytes: &'a [u8],
    checkpoint: &impl Fn() -> serde_json::Result<()>,
) -> serde_json::Result<Vec<&'a [u8]>> {
    #[derive(Deserialize)]
    struct RawMessage<'a> {
        #[serde(borrow)]
        content: Vec<&'a RawValue>,
    }

    if bytes.len() <= CHECKPOINT_BYTES {
        let message: RawMessage<'_> = serde_json::from_slice(bytes)?;
        return Ok(message.content.into_iter().map(|part| part.get().as_bytes()).collect());
    }

    // RawValue borrows directly from a slice but cannot checkpoint its scan.
    // Use serde's streaming skip parser to get exact offsets for large items.
    let mut tail = bytes;
    let mut parts = None;
    expect_json_byte(&mut tail, b'{', checkpoint)?;
    loop {
        let key = take_json_value(&mut tail, checkpoint)?;
        expect_json_byte(&mut tail, b':', checkpoint)?;
        if key.first() != Some(&b'"') {
            return Err(invalid_measured_message("invalid serialized message key"));
        }
        if key == br#""content""# || (key.len() <= 2 + 6 * "content".len() && key.contains(&b'\\')
            && serde_json::from_slice::<String>(key).is_ok_and(|key| key == "content"))
        {
            if parts.is_some() {
                return Err(invalid_measured_message("duplicate serialized message content"));
            }
            expect_json_byte(&mut tail, b'[', checkpoint)?;
            let mut content = Vec::new();
            skip_json_whitespace(&mut tail, checkpoint)?;
            if tail.first() != Some(&b']') {
                loop {
                    content.push(take_json_value(&mut tail, checkpoint)?);
                    skip_json_whitespace(&mut tail, checkpoint)?;
                    if tail.first() == Some(&b']') {
                        break;
                    }
                    expect_json_byte(&mut tail, b',', checkpoint)?;
                }
            }
            expect_json_byte(&mut tail, b']', checkpoint)?;
            parts = Some(content);
        } else {
            take_json_value(&mut tail, checkpoint)?;
        }
        skip_json_whitespace(&mut tail, checkpoint)?;
        if tail.first() == Some(&b'}') {
            break;
        }
        expect_json_byte(&mut tail, b',', checkpoint)?;
    }
    expect_json_byte(&mut tail, b'}', checkpoint)?;
    skip_json_whitespace(&mut tail, checkpoint)?;
    if !tail.is_empty() {
        return Err(invalid_measured_message("trailing bytes after measured message"));
    }
    parts.ok_or_else(|| invalid_measured_message("serialized message has no content"))
}

fn skip_json_whitespace(
    tail: &mut &[u8],
    checkpoint: &impl Fn() -> serde_json::Result<()>,
) -> serde_json::Result<()> {
    while !tail.is_empty() {
        checkpoint()?;
        let chunk = &tail[..tail.len().min(CHECKPOINT_BYTES)];
        if let Some(offset) = chunk.iter().position(|byte| !matches!(byte, b' ' | b'\n' | b'\r' | b'\t')) {
            *tail = &tail[offset..];
            break;
        }
        *tail = &tail[chunk.len()..];
    }
    Ok(())
}

fn expect_json_byte(
    tail: &mut &[u8],
    byte: u8,
    checkpoint: &impl Fn() -> serde_json::Result<()>,
) -> serde_json::Result<()> {
    skip_json_whitespace(tail, checkpoint)?;
    *tail = tail.strip_prefix(&[byte]).ok_or_else(|| invalid_measured_message("invalid serialized message"))?;
    Ok(())
}

fn take_json_value<'a>(
    tail: &mut &'a [u8],
    checkpoint: &impl Fn() -> serde_json::Result<()>,
) -> serde_json::Result<&'a [u8]> {
    skip_json_whitespace(tail, checkpoint)?;
    let failure = std::cell::Cell::new(None);
    let mut stream = serde_json::Deserializer::from_reader(CheckpointReader::new(tail, checkpoint, &failure))
        .into_iter::<serde::de::IgnoredAny>();
    let parsed = stream.next();
    if let Some(error) = failure.take() {
        return Err(error);
    }
    parsed.ok_or_else(|| invalid_measured_message("missing serialized message value"))??;
    let (value, rest) = tail.split_at(stream.byte_offset());
    *tail = rest;
    Ok(value)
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
    response_item_fingerprint_with_checkpoint(item, &|| Ok(())).ok().flatten()
}

fn response_item_fingerprint_with_checkpoint(
    item: &ResponseItem,
    checkpoint: &impl Fn() -> serde_json::Result<()>,
) -> serde_json::Result<Option<[u8; 32]>> {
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
        return Ok(None);
    };
    let mut hasher = Sha256::new();
    hasher.update(RESPONSE_ITEM_FINGERPRINT_DOMAIN);
    serde_json::to_writer(
        CheckpointWriter::new(DigestWriter(&mut hasher), checkpoint),
        &MessageIdentity {
            kind: "message",
            id: id.as_ref(),
            role,
            content,
            phase: phase.as_ref(),
        },
    )?;
    checkpoint()?;
    Ok(Some(hasher.finalize().into()))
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

const MAX_TOOL_TOKENIZER_BYTES: usize = 128 * 1024;

struct RetainedToolResultTokenLookup<'a> {
    source: &'a RetainedToolResultTokens,
    positions: [HashMap<String, Option<usize>>; 2],
}

impl<'a> RetainedToolResultTokenLookup<'a> {
    fn new(
        sidecar: &'a PromptProvenanceSidecar,
        checkpoint: &impl Fn() -> serde_json::Result<()>,
    ) -> serde_json::Result<Option<Self>> {
        let Some(source) = &sidecar.tool_result_token_source else { return Ok(None) };
        let Some(items) = source.items.upgrade() else { return Ok(None) };
        let mut positions: [HashMap<String, Option<usize>>; 2] = Default::default();
        // Retain only lookup keys during diagnostics, not the raw history Arc.
        // An ambiguous legacy ID takes the representation-checked fallback.
        for (index, item) in items.iter().enumerate() {
            checkpoint()?;
            if let Some((kind, false, call_id)) = crate::tool_occurrence::identity(item)
                && let Some(positions) = positions.get_mut(usize::from(kind))
            {
                positions.entry(call_id.to_owned())
                    .and_modify(|position| *position = None)
                    .or_insert(Some(index));
            }
        }
        Ok(Some(Self { source, positions }))
    }

    fn count(
        &self,
        item: &ResponseItem,
        serialized: &[u8],
        checkpoint: &impl Fn() -> serde_json::Result<()>,
    ) -> serde_json::Result<Option<u64>> {
        let Some((kind, false, id)) = crate::tool_occurrence::identity(item) else {
            return Ok(None);
        };
        let Some(index) = self.positions[usize::from(kind)].get(id).copied().flatten() else {
            return Ok(None);
        };

        // Neither the logical item nor the wire bytes imply the exact retained
        // representation: projections can substitute receipts or encode a
        // different envelope. Compare the actual bytes without copying them.
        {
            let Some(items) = self.source.items.upgrade() else { return Ok(None) };
            let mut writer = CheckpointWriter::new(ExactBytes(serialized), checkpoint);
            let matched = serde_json::to_writer(&mut writer, &items[index]);
            match matched {
                Ok(()) if writer.inner.0.is_empty() => {}
                Ok(()) => return Ok(None),
                Err(error) if error.io_error_kind() == Some(std::io::ErrorKind::InvalidData) => {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            }
        }
        if let Some(count) = self.source.counts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).get(&index).copied()
        {
            return Ok(Some(count));
        }
        checkpoint()?;
        let count = tool_result_tokens(serialized);
        checkpoint()?;
        self.source.counts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).insert(index, count);
        Ok(Some(count))
    }
}

struct ExactBytes<'a>(&'a [u8]);

impl std::io::Write for ExactBytes<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let Some(rest) = self.0.strip_prefix(bytes) else {
            return Err(std::io::ErrorKind::InvalidData.into());
        };
        self.0 = rest;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn tool_result_tokens(serialized: &[u8]) -> u64 {
    u64::try_from(model_token_count(std::str::from_utf8(serialized).unwrap_or_default()))
        .unwrap_or(u64::MAX)
}

/// Keep a bounded exact-byte fallback for standalone or reprojected requests
/// that do not match a retained history output. Never tokenize while locked.
fn cached_tool_result_tokens(serialized: &[u8], hash: [u8; 32]) -> u64 {
    const MAX_BYTES: usize = 4 * 1024 * 1024;
    const MAX_ENTRY_BYTES: usize = MAX_TOOL_TOKENIZER_BYTES;
    const MAX_ENTRIES: usize = 512;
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
    let tokens = tool_result_tokens(serialized);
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


