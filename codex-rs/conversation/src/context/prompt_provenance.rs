mod breakdown;
mod measurement;

pub use breakdown::PromptContextBreakdown;
pub use breakdown::PromptContextMeasurement;
pub use measurement::content_aware_serialized_tokens;
pub use measurement::strip_prompt_image_urls;

use measurement::CheckpointWriter;
use crate::digest_writer::DigestWriter;
use crate::stable_context::StableContextKind;
use crate::stable_context::StableContextManifest;
use codex_protocol::ResponseItemId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;

// These identities live only in the in-memory sidecar. One JSON message follows
// the domain, so no length prefix or serialized buffer is needed.
const RESPONSE_ITEM_FINGERPRINT_DOMAIN: &[u8] = b"codex.prompt-response-item.v2";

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
    EnvironmentPermissions,
    TaskInput,
    History,
    /// Client-executed tool results returned to the model (command output,
    /// file bodies, MCP results). Their calls and other items stay `History`.
    ToolOutputs,
    OtherInjected,
}

impl PromptContextCategory {
    pub const ALL: [Self; 15] = [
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
        Self::EnvironmentPermissions,
        Self::TaskInput,
        Self::History,
        Self::ToolOutputs,
        Self::OtherInjected,
    ];

    pub const FIXED_PREFIX: [Self; 11] = [
        Self::BaseSystem,
        Self::ToolSchemas,
        Self::Repository,
        Self::AgentRole,
        Self::Skills,
        Self::SkillCatalog,
        Self::Plugins,
        Self::PluginCatalog,
        Self::AppDesktop,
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
                .unwrap_or_else(|| unreachable!("exact fragment position is aligned"));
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

    /// Rebuild alignment only when a full reseed changes the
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
