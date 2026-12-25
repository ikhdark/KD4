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
mod replayed;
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
use classification::classify_stable_text;
use classification::is_legacy_repository_observation;
use classification::known_open_marker_kind;
use projection::project_items;
use manifest::component_from_text;
use manifest::semantic_id;
use crate::context::UserInstructions;
use crate::context::world_state::AgentsMdState;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
pub use envelope_shared::envelope_shared_context_indices;
pub use item_identity::is_trusted_stable_context_item;
pub use item_identity::is_unsettled_tool_recovery_notice;
pub use item_identity::mark_trusted_stable_context_item;
pub use item_identity::normalize_provider_context_item_id;
pub use item_identity::provider_context_item_id_needs_normalization;
pub use replayed::replayed_system_item;
pub use replayed::retire_replayed_instructions;
pub use slots::StableContextKind;
pub use turn_contribution::turn_contribution_removal;
pub use turn_contribution::turn_contribution_text;
pub(crate) use replayed::is_empty_replayed_context;
pub(crate) use replayed::is_retired_user_context;
use slots::StableContextSlot;

pub(crate) const PERMISSIONS_REMOVED: &str = "<permissions instructions state=\"removed\" />";
pub(crate) const ENVIRONMENT_REMOVED: &str = "<environment_context state=\"removed\" />";
pub(crate) const SUBAGENTS_REMOVED: &str = "<subagents_context state=\"removed\" />";
const REPOSITORY_OPEN_TAG: &str = UserInstructions::OPEN_MARKER;
const REPOSITORY_CLOSE_TAG: &str = UserInstructions::CLOSE_MARKER;
const REPOSITORY_REMOVAL_NOTICE: &str = AgentsMdState::REMOVAL_NOTICE;
const ROOT_COORDINATOR_PREFIX: &str =
    "You are `/root`, the primary agent in a team of agents collaborating";
const ROOT_ORCHESTRATION_OPEN_TAG: &str = "<root_orchestration_instructions>";
const ROOT_ORCHESTRATION_CLOSE_TAG: &str = "</root_orchestration_instructions>";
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

/// Selects whether normalized history is being prepared for an actual model
/// sampling request or for a compatibility-sensitive generic caller.
///
/// Generic callers deliberately retain the complete normalized history. This
/// keeps compaction, finalization, and other non-sampling paths fail-open while
/// allowing sampling to opt into canonical stable-context projection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StableContextTarget {
    Sampling,
    FailOpen,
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

#[derive(Clone, Debug)]
pub(crate) struct StableContextProjection {
    pub(crate) items: Arc<[ResponseItem]>,
    pub(crate) fallback_items: Arc<[ResponseItem]>,
    pub(crate) manifest: StableContextManifest,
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
            unreachable!("stable context occurrences only reference messages");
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
            unreachable!("stable context occurrences only reference messages");
        };
        let content_index = self.payload_content_index.unwrap_or(self.content_index);
        let ContentItem::InputText { text } = &content[content_index] else {
            unreachable!("stable context occurrences only reference input text");
        };
        text
    }

    fn turn_id<'a>(&self, items: &'a [ResponseItem]) -> Option<&'a str> {
        items[self.item_index].turn_id()
    }
}

enum StableContextEdits {
    Replacement(Vec<ResponseItem>),
    DropHistoryParts(HashMap<usize, HashSet<usize>>),
}

impl StableContextEdits {
    fn replacement(self) -> Vec<ResponseItem> {
        let Self::Replacement(items) = self else {
            unreachable!("only owned sampling history uses removal edits");
        };
        items
    }

    fn apply_to_owned(self, mut items: Vec<ResponseItem>) -> Vec<ResponseItem> {
        let removals = match self {
            Self::Replacement(replacement) => return replacement,
            Self::DropHistoryParts(removals) => removals,
        };
        let mut item_index = 0usize;
        items.retain_mut(|item| {
            let position = item_index;
            item_index += 1;
            let Some(removals) = removals.get(&position) else { return true };
            let trusted = is_trusted_stable_context_item(item);
            let ResponseItem::Message { content, .. } = item else {
                unreachable!("removal positions refer to classified message parts");
            };
            let mut content_index = 0usize;
            content.retain(|_| {
                let retained = !removals.contains(&content_index);
                content_index += 1;
                retained
            });
            if content.is_empty() {
                return false;
            }
            // Match projected_message's treatment of owner-trusted survivors.
            if trusted {
                mark_trusted_stable_context_item(item);
            }
            true
        });
        items
    }
}

pub(crate) fn project_stable_context(
    items: Arc<[ResponseItem]>,
    target: StableContextTarget,
) -> StableContextProjection {
    let (projected, manifest, _) =
        project_stable_context_inner(&items, target, false, false, true);
    let items = projected.map(|edits| Arc::from(edits.replacement())).unwrap_or(items);
    StableContextProjection {
        fallback_items: Arc::clone(&items),
        items,
        manifest,
    }
}

/// Replacement history must retain trusted identity, source order, and the
/// presence markers needed to project the installed history again.
pub fn project_compaction_context(items: Arc<[ResponseItem]>) -> Vec<ResponseItem> {
    let (projected, _, _) =
        project_stable_context_inner(&items, StableContextTarget::Sampling, true, false, false);
    projected.map(StableContextEdits::replacement).unwrap_or_else(|| items.to_vec())
}

/// Keep sent replacements and retractions in place until compaction.
pub(crate) fn project_sampling_history_with_receipt(
    items: Vec<ResponseItem>,
) -> StableContextProjection {
    let (projected, filtering_manifest, retained_manifest) =
        project_stable_context_inner(&items, StableContextTarget::Sampling, true, true, true);
    let items: Arc<[ResponseItem]> = match projected {
        Some(edits) => edits.apply_to_owned(items),
        None => items,
    }.into();
    let projection = match retained_manifest {
        Some(manifest) => StableContextProjection {
            fallback_items: Arc::clone(&items),
            items,
            manifest,
        },
        None => project_stable_context(items, StableContextTarget::FailOpen),
    };
    StableContextProjection {
        manifest: projection.manifest.with_filtering_receipts(filtering_manifest.components),
        ..projection
    }
}

fn project_stable_context_inner(
    items: &[ResponseItem],
    target: StableContextTarget,
    preserve_history: bool,
    retain_task_state_history: bool,
    collect_metadata: bool,
) -> (
    Option<StableContextEdits>,
    StableContextManifest,
    Option<StableContextManifest>,
) {
    let mut occurrences = Vec::new();
    let mut ambiguous = false;
    let mut ambiguous_kinds = HashSet::new();
    let mut latest_real_user = None;
    let mut user_insertion_by_turn = HashMap::<&str, usize>::new();

    for (item_index, item) in items.iter().enumerate() {
        let ResponseItem::Message { role, content, .. } = item else {
            continue;
        };
        let trusted_stable_context = is_trusted_stable_context_item(item);
        let occurrence_start = occurrences.len();
        let mut ambiguous_item = false;
        let mut contains_stable = false;
        let mut contains_ordinary_user_content = false;
        let mut contains_unprojectable = false;
        let mut content_index = 0;
        while let Some(content_item) = content.get(content_index) {
            let ContentItem::InputText { text } = content_item else {
                contains_unprojectable = true;
                contains_ordinary_user_content = true;
                content_index += 1;
                continue;
            };
            let classification = if !trusted_stable_context {
                None
            } else {
                classify_stable_text(role, text)
            };
            if trusted_stable_context && let Some(classification) = classification {
                contains_stable = true;
                let payload_content_index = match classification.payload {
                    StablePayload::Inline | StablePayload::Removed => None,
                    StablePayload::FollowingText => {
                        let Some(ContentItem::InputText { .. }) = content.get(content_index + 1)
                        else {
                            ambiguous = true;
                            ambiguous_item = true;
                            ambiguous_kinds.insert(classification.slot.kind());
                            contains_ordinary_user_content = true;
                            content_index += 1;
                            continue;
                        };
                        Some(content_index + 1)
                    }
                };
                occurrences.push(Occurrence {
                    item_index,
                    content_index,
                    payload_content_index,
                    slot: classification.slot,
                    explicitly_removed: classification.payload == StablePayload::Removed,
                });
                content_index += 1 + usize::from(payload_content_index.is_some());
            } else if trusted_stable_context
                && !is_legacy_repository_observation(role, text)
                && let Some(kind) = known_open_marker_kind(text)
            {
                ambiguous = true;
                ambiguous_item = true;
                ambiguous_kinds.insert(kind);
                contains_ordinary_user_content = true;
                content_index += 1;
            } else {
                contains_ordinary_user_content = true;
                content_index += 1;
            }
        }
        // Splitting a registered fragment away from images or output text
        // would alter its model-visible structure. Ordinary assistant/image
        // history remains eligible for projection.
        if contains_stable && contains_unprojectable {
            ambiguous = true;
            ambiguous_item = true;
        }
        if ambiguous_item {
            // A mixed/ambiguous message stays whole. Fail open for its kinds,
            // not for independent, well-formed instruction sources.
            ambiguous_kinds.extend(
                occurrences[occurrence_start..]
                    .iter()
                    .map(|item| item.slot.kind()),
            );
        }
        if role == "user"
            && contains_ordinary_user_content
            && !trusted_stable_context
            && codex_context_fragments::is_user_turn_boundary(item)
        {
            latest_real_user = Some(item_index);
            if let Some(turn_id) = item.turn_id() {
                user_insertion_by_turn.entry(turn_id).or_insert(item_index);
            }
        }
    }

    let target_fail_open = target == StableContextTarget::FailOpen;
    let mut retained_ambiguous = Vec::new();
    if ambiguous && target == StableContextTarget::Sampling {
        occurrences.retain(|occurrence| {
            if ambiguous_kinds.contains(&occurrence.slot.kind()) {
                retained_ambiguous.push(*occurrence);
                false
            } else {
                true
            }
        });
    }
    let enabled =
        target == StableContextTarget::Sampling && (!ambiguous || !occurrences.is_empty());
    let fail_open = ambiguous || target_fail_open;
    let (projected, components, retained_components) = if enabled {
        let (projected, mut components, mut retained_components) = project_items(
            items,
            &occurrences,
            latest_real_user,
            &user_insertion_by_turn,
            preserve_history,
            retain_task_state_history,
            collect_metadata,
        );
        if collect_metadata && !retained_ambiguous.is_empty() {
            for occurrence in retained_ambiguous {
                let component = unprojected_component(items, &occurrence, true);
                if let Some(retained) = retained_components.as_mut() {
                    retained.push((occurrence.position(), component.clone()));
                }
                components.push((occurrence.position(), component));
            }
        }
        (projected, components, retained_components)
    } else {
        let components = if collect_metadata {
            occurrences.iter().chain(&retained_ambiguous).map(|occurrence| (
                occurrence.position(),
                unprojected_component(items, occurrence, fail_open),
            )).collect()
        } else {
            Vec::new()
        };
        let retained = (collect_metadata && retain_task_state_history)
            .then(|| components.clone());
        (None, components, retained)
    };
    (
        projected,
        StableContextManifest::from_components(in_source_order(components), enabled, fail_open),
        retained_components.map(|components| {
            StableContextManifest::from_components(in_source_order(components), false, true)
        }),
    )
}

type PositionedStableComponents = Vec<((usize, usize), StableContextComponent)>;

fn in_source_order(mut components: PositionedStableComponents) -> Vec<StableContextComponent> {
    if !components.windows(2).all(|pair| pair[0].0 <= pair[1].0) {
        components.sort_unstable_by_key(|(position, _)| *position);
    }
    components.into_iter().map(|(_, component)| component).collect()
}

fn analyze_unprojected(
    items: &[ResponseItem],
    occurrences: &[Occurrence],
    retained_fallback: bool,
) -> Vec<StableContextComponent> {
    occurrences
        .iter()
        .map(|occurrence| unprojected_component(items, occurrence, retained_fallback))
        .collect()
}

fn unprojected_component(
    items: &[ResponseItem],
    occurrence: &Occurrence,
    retained_fallback: bool,
) -> StableContextComponent {
    let mut component = component_from_text(
        occurrence.slot.kind(),
        occurrence.slot.semantic_key().as_ref(),
        occurrence.text(items),
        true,
        if retained_fallback {
            StableContextDisposition::RetainedFallback
        } else {
            StableContextDisposition::Unchanged
        },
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
