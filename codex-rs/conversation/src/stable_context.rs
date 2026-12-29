//! Projection of stable context: marker constants, target and disposition types, occurrences, edits and the projection entry points.

mod classification;
mod envelope_shared;
mod filtering;
mod identity_sections;
mod item_identity;
mod item_sections;
mod manifest;
mod multi_agent_policy;
mod projection;
mod retractions;
mod slots;
mod turn_contribution;

pub use crate::stable_context::identity_sections::configured_developer_instructions_sections;
pub use crate::stable_context::retractions::disabled_builtin_retractions;
pub use filtering::filter_unchanged_stable_context_items;
pub use crate::stable_context::retractions::is_redundant_retraction;
pub use crate::stable_context::identity_sections::multi_agent_usage_hint_sections;
pub use crate::stable_context::retractions::retractable_markers;
pub use crate::stable_context::retractions::turn_contribution_authority_retractions;
pub(crate) use filtering::filter_unchanged_sampling_context_items;
pub(crate) use crate::stable_context::multi_agent_policy::retain_current_multi_agent_policy;
pub(crate) use crate::stable_context::item_sections::stable_content_sections;
pub(crate) use filtering::has_trusted_repository_diff;
pub use manifest::RequestScaffoldPrefix;
pub use manifest::StableContextComponent;
pub use manifest::StableContextIdentity;
pub use manifest::StableContextManifest;
pub use manifest::short_hash;

use classification::StablePayload;
use crate::stable_context::item_sections::StableItemState;
use crate::stable_context::item_sections::classify_stable_item;
use projection::current_context_items;
use projection::slot_receipts;
use manifest::component_from_text;
use manifest::semantic_id;
use crate::context::UserInstructions;
use crate::context::world_state::AgentsMdState;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use std::collections::HashSet;
pub use envelope_shared::envelope_shared_context_indices;
pub use item_identity::UNSETTLED_TOOLS_ITEM_ID_BASE;
pub use item_identity::is_trusted_stable_context_item;
pub use item_identity::is_unsettled_tool_recovery_notice;
pub use item_identity::mark_trusted_stable_context_item;
pub use item_identity::normalize_provider_context_item_id;
pub use item_identity::provider_context_item_id_needs_normalization;
pub use slots::StableContextKind;
pub use turn_contribution::turn_contribution_open_tag;
pub use turn_contribution::turn_contribution_removal;
pub use turn_contribution::turn_contribution_text;
use slots::StableContextSlot;

const OCCURRENCES_ARE_MESSAGES: &str = "stable context occurrences only reference messages";

pub(crate) const PERMISSIONS_REMOVED: &str = "<permissions instructions state=\"removed\" />";
pub(crate) const ENVIRONMENT_REMOVED: &str = "<environment_context state=\"removed\" />";
pub(crate) const SUBAGENTS_REMOVED: &str = "<subagents_context state=\"removed\" />";
const REPOSITORY_OPEN_TAG: &str = UserInstructions::OPEN_MARKER;
const REPOSITORY_CLOSE_TAG: &str = UserInstructions::CLOSE_MARKER;
const REPOSITORY_REMOVAL_NOTICE: &str = AgentsMdState::REMOVAL_NOTICE;
const ROOT_COORDINATOR_PREFIX: &str =
    "You are `/root`, the primary agent in a team of agents collaborating";
const DEVELOPER_INSTRUCTIONS_PRESENT_MARKER: &str =
    "<configured_developer_instructions state=\"present\" />";
const DEVELOPER_INSTRUCTIONS_REMOVED_MARKER: &str =
    "<configured_developer_instructions state=\"removed\" />";
const MULTI_AGENT_USAGE_HINT_PRESENT_MARKER: &str = "<multi_agent_usage_hint state=\"present\" />";
const MULTI_AGENT_USAGE_HINT_REMOVED_MARKER: &str = "<multi_agent_usage_hint state=\"removed\" />";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StableContextDisposition {
    Unchanged,
    Replaced,
    Removed,
    Gated,
    RetainedFallback,
}

impl StableContextDisposition {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::Replaced => "replaced",
            Self::Removed => "removed",
            Self::Gated => "gated",
            Self::RetainedFallback => "retained_fallback",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Occurrence {
    item_index: usize,
    content_index: usize,
    payload_content_index: Option<usize>,
    slot: StableContextSlot,
    explicitly_removed: bool,
}

impl Occurrence {
    fn position(self) -> (usize, usize) {
        (self.item_index, self.content_index)
    }

    fn role<'a>(&self, items: &'a [ResponseItem]) -> &'a str {
        let ResponseItem::Message { role, .. } = &items[self.item_index] else {
            unreachable!("{OCCURRENCES_ARE_MESSAGES}");
        };
        role
    }

    fn payload_state_key(self) -> &'static [u8] {
        if self.explicitly_removed {
            b"removed"
        } else if self.payload_content_index.is_some() {
            b"following_text"
        } else {
            b"inline"
        }
    }

    fn text<'a>(&self, items: &'a [ResponseItem]) -> &'a str {
        let ResponseItem::Message { content, .. } = &items[self.item_index] else {
            unreachable!("{OCCURRENCES_ARE_MESSAGES}");
        };
        let content_index = self.payload_content_index.unwrap_or(self.content_index);
        let ContentItem::InputText { text } = &content[content_index] else {
            unreachable!("stable context occurrences only reference input text");
        };
        text
    }
}

/// Replacement history must retain trusted identity, source order, and the
/// presence markers needed to project the installed history again.
pub fn project_compaction_context(items: &[ResponseItem]) -> Vec<ResponseItem> {
    current_context_items(items, &StableOccurrences::scan(items).unambiguous)
}

/// Describe the context a sampling prompt sends. Its messages keep their bytes
/// and positions: a replacement or retraction changes the authority of what was
/// sent before it, and only compaction collapses those messages.
pub(crate) fn describe_sampling_context(
    items: &[ResponseItem],
    has_user_request: bool,
) -> StableContextManifest {
    let occurrences = StableOccurrences::scan(items);
    let describe = |occurrences: &[Occurrence]| {
        occurrences
            .iter()
            .map(|occurrence| (occurrence.position(), retained_component(items, occurrence)))
            .collect::<PositionedStableComponents>()
    };
    let ambiguous = describe(&occurrences.ambiguous);
    let mut sent = describe(&occurrences.unambiguous);
    let receipts = has_user_request.then(|| {
        let mut receipts = slot_receipts(items, &occurrences.unambiguous, &sent);
        receipts.extend(ambiguous.iter().cloned());
        StableContextManifest::from_components(in_source_order(receipts)).components
    });
    sent.extend(ambiguous);
    let manifest = StableContextManifest::from_components(in_source_order(sent));
    match receipts {
        Some(receipts) => manifest.with_filtering_receipts(receipts),
        None => manifest,
    }
}

struct StableOccurrences {
    unambiguous: Vec<Occurrence>,
    /// Occurrences of a kind that some message carries in an unreadable form,
    /// so none of them can be called current.
    ambiguous: Vec<Occurrence>,
}

impl StableOccurrences {
    fn scan(items: &[ResponseItem]) -> Self {
        let mut occurrences = Vec::new();
        let mut ambiguous_kinds = HashSet::new();
        for (item_index, item) in items.iter().enumerate() {
            if !matches!(item, ResponseItem::Message { .. }) {
                continue;
            }
            let sections = match classify_stable_item(item) {
                StableItemState::Parsed(sections) => sections,
                StableItemState::Ambiguous(kinds, sections) => {
                    ambiguous_kinds.extend(kinds);
                    sections
                }
            };
            occurrences.extend(sections.into_iter().map(|section| Occurrence {
                item_index,
                content_index: section.content.start,
                payload_content_index: (section.entry.payload_state == StablePayload::FollowingText)
                    .then_some(section.content.start + 1),
                slot: section.entry.slot,
                explicitly_removed: section.entry.payload_state == StablePayload::Removed,
            }));
        }
        let (ambiguous, unambiguous) = occurrences
            .into_iter()
            .partition(|occurrence| ambiguous_kinds.contains(&occurrence.slot.kind()));
        Self { unambiguous, ambiguous }
    }
}

type PositionedStableComponents = Vec<((usize, usize), StableContextComponent)>;

fn in_source_order(mut components: PositionedStableComponents) -> Vec<StableContextComponent> {
    if !components.windows(2).all(|pair| pair[0].0 <= pair[1].0) {
        components.sort_unstable_by_key(|(position, _)| *position);
    }
    components.into_iter().map(|(_, component)| component).collect()
}

fn retained_component(items: &[ResponseItem], occurrence: &Occurrence) -> StableContextComponent {
    let mut component = component_from_text(
        occurrence.slot.kind(),
        occurrence.slot.semantic_key().as_ref(),
        occurrence.text(items),
        StableContextDisposition::RetainedFallback,
    );
    component.identity.semantic_id = semantic_id(
        occurrence.slot.kind(),
        &[
            occurrence.slot.semantic_key().as_bytes(),
            occurrence.role(items).as_bytes(),
            occurrence.payload_state_key(),
            &component.identity.content_hash,
        ],
    );
    component
}
