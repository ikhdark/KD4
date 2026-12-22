mod classification;
mod filtering;
mod manifest;
mod projection;

pub use filtering::configured_developer_instructions_sections;
pub use filtering::disabled_builtin_retractions;
pub use filtering::filter_unchanged_stable_context_items;
pub use filtering::is_redundant_retraction;
pub use filtering::multi_agent_usage_hint_sections;
pub use filtering::retractable_markers;
pub use filtering::turn_contribution_authority_retractions;
pub(crate) use filtering::filter_unchanged_sampling_context_items;
pub(crate) use filtering::retain_current_multi_agent_policy;
pub(crate) use filtering::stable_content_sections;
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
use codex_context_fragments::is_trusted_stable_context_id;
use codex_protocol::ResponseItemId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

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
const TRUSTED_STABLE_CONTEXT_ITEM_ID_BASE: &str = "msg_sctx";

pub fn turn_contribution_text(index: usize, text: &str) -> String {
    format!(
        "<turn_context_contribution index=\"{index}\">\nCurrent contribution for this source; replaces earlier values with the same index.\n{text}\n</turn_context_contribution>"
    )
}

pub fn turn_contribution_removal(index: usize) -> String {
    format!("<turn_context_contribution index=\"{index}\" state=\"removed\" />")
}

/// Marks a message as stable context emitted by a trusted core producer.
///
/// The marker uses the existing durable response-item ID field so it survives
/// rollout persistence and compaction without extending strongly typed
/// Responses metadata. Ordinary user messages receive `msg_<item-id>` IDs at
/// ingestion and therefore cannot acquire this core-owned prefix from text.
/// Provider output is normalized at the response-stream boundary to reserve it.
pub fn mark_trusted_stable_context_item(item: &mut ResponseItem) {
    let ResponseItem::Message { id, .. } = item else {
        return;
    };
    if id.as_ref().is_some_and(is_trusted_stable_context_id) {
        return;
    }
    *id = Some(ResponseItemId::new(TRUSTED_STABLE_CONTEXT_ITEM_ID_BASE));
}

/// Keep provider IDs outside the namespaces reserved for local context, user input,
/// and loader-owned integrity diagnostics.
/// The deterministic replacement keeps added/done events and response history
/// aligned without changing ordinary provider IDs or durable local context IDs.
pub fn normalize_provider_context_item_id(item: &mut ResponseItem) {
    if !provider_context_item_id_needs_normalization(item) {
        return;
    }
    if let ResponseItem::Message { id: Some(id), .. } = item {
        *id = ResponseItemId::with_suffix("msg_provider", id.as_str());
    }
}

pub fn provider_context_item_id_needs_normalization(item: &ResponseItem) -> bool {
    if let ResponseItem::Message { id: Some(id), .. } = item
        && (is_trusted_stable_context_id(id)
            || codex_context_fragments::is_code_mode_notification_id(id)
            || crate::event_mapping::is_user_input_item_id(id)
            || codex_rollout::is_rollout_reconstruction_notice_id(id)
            || id.as_str().starts_with("msg_turn_advice_")
            || id.as_str().starts_with("msg_provider_"))
    {
        true
    } else {
        false
    }
}

pub fn is_trusted_stable_context_item(item: &ResponseItem) -> bool {
    item.id().is_some_and(is_trusted_stable_context_id)
}

fn all_retired_text(content: &[ContentItem], retired: fn(&str) -> bool) -> bool {
    !content.is_empty()
        && content.iter().all(|part| {
            matches!(part, ContentItem::InputText { text } if retired(text))
        })
}

pub(crate) fn is_retired_user_context(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { role, content, .. }
        if role == "user" && is_trusted_stable_context_item(item)
            && all_retired_text(content, classification::retired_instructions))
}

/// Old histories counted only trusted, all-selection system messages. Convert
/// those before normal history admission rejects system messages, not after
/// generation end positions have already been checked.
pub fn replayed_system_item(item: &ResponseItem) -> std::borrow::Cow<'_, ResponseItem> {
    if let ResponseItem::Message { role, content, id, phase, internal_chat_message_metadata_passthrough } = item
        && role == "system"
        && is_trusted_stable_context_item(item)
        && all_retired_text(content, classification::retired_selection)
    {
        return std::borrow::Cow::Owned(ResponseItem::Message {
            id: id.clone(),
            role: "developer".into(),
            content: Vec::new(),
            phase: phase.clone(),
            internal_chat_message_metadata_passthrough: internal_chat_message_metadata_passthrough.clone(),
        });
    }
    std::borrow::Cow::Borrowed(item)
}

/// Project only host-authored historical fragments out of reconstructed
/// context. A paired payload belongs to its marker even if it resembles XML.
pub fn retire_replayed_instructions(item: &mut ResponseItem) {
    if !is_trusted_stable_context_item(item) {
        return;
    }
    let ResponseItem::Message { role, content, .. } = item else {
        return;
    };
    if !matches!(role.as_str(), "user" | "developer") || content.is_empty() {
        return;
    }
    let mut payload = false;
    content.retain_mut(|part| {
        let protected = std::mem::take(&mut payload);
        let ContentItem::InputText { text } = part else {
            return true;
        };
        if protected {
            return true;
        }
        if role == "developer" {
            payload = matches!(
                text.trim(),
                DEVELOPER_INSTRUCTIONS_PRESENT_MARKER | MULTI_AGENT_USAGE_HINT_PRESENT_MARKER
            );
            if classification::retired_developer_notice(text) {
                return false;
            }
            if let Some(range) = classification::retired_plugin_hint(text) {
                text.replace_range(range, "");
                return !text.is_empty();
            }
        }
        !classification::retired_instructions(text)
    });
    // An empty trusted developer message holds its canonical index without
    // acting as a user turn, search anchor, or executable instruction.
    if content.is_empty() {
        *role = "developer".into();
    }
}

pub(crate) fn is_empty_replayed_context(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { role, content, .. }
        if role == "developer" && content.is_empty() && is_trusted_stable_context_item(item))
}

/// Resume-owned uncertainty, not a quoted warning or a provider-created message.
/// The enclosing stable-context namespace is already reserved at provider ingress.
pub fn is_unsettled_tool_recovery_notice(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { id: Some(id), role, .. }
        if role == "developer" && id.as_str().starts_with("msg_sctx_unsettled_tools_"))
}

/// Indices of the leading history items that a request builder may send
/// with its envelope: trusted developer items that carry only the present
/// multi-agent usage hint or only the multi-agent mode block. Their text does
/// not depend on the workspace, unlike permissions, environment or repository
/// context. Only the leading developer run is searched, so no user or later
/// item changes relative order.
pub fn envelope_shared_context_indices<'a>(
    history: impl IntoIterator<Item = &'a ResponseItem>,
) -> Vec<usize> {
    history
        .into_iter()
        .take_while(|item| matches!(item, ResponseItem::Message { role, .. } if role == "developer"))
        .enumerate()
        .filter(|(_, item)| is_envelope_shared_context_item(item))
        .map(|(index, _)| index)
        .collect()
}

fn is_envelope_shared_context_item(item: &ResponseItem) -> bool {
    let ResponseItem::Message { role, content, .. } = item else {
        return false;
    };
    role == "developer"
        && is_trusted_stable_context_item(item)
        && match content.as_slice() {
            [ContentItem::InputText { text: marker }, ContentItem::InputText { .. }] => {
                marker.trim() == MULTI_AGENT_USAGE_HINT_PRESENT_MARKER
            }
            [ContentItem::InputText { text }] => classify_stable_text(role, text)
                .is_some_and(|classification| classification.slot == StableContextSlot::MultiAgent),
            _ => false,
        }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StableContextKind {
    BaseModel,
    Repository,
    DesktopApp,
    AppContext,
    Plugins,
    RecommendedPlugins,
    Environment,
    EnvironmentPermissions,
    ModelSwitch,
    Personality,
    DeveloperInstructions,
    RootCoordinator,
    MultiAgent,
    MultiAgentUsageHint,
    ToolSchemas,
    RequestUserInput,
    Wait,
    TurnContribution,
    DynamicHistory,
    TaskState,
    RepositoryObservation,
}

impl StableContextKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BaseModel => "base_model",
            Self::Repository => "repository",
            Self::DesktopApp => "desktop_app",
            Self::AppContext => "app_context",
            Self::Plugins => "plugins",
            Self::RecommendedPlugins => "recommended_plugins",
            Self::Environment => "environment",
            Self::EnvironmentPermissions => "environment_permissions",
            Self::ModelSwitch => "model_switch",
            Self::Personality => "personality",
            Self::DeveloperInstructions => "developer_instructions",
            Self::RootCoordinator => "root_coordinator",
            Self::MultiAgent => "multi_agent",
            Self::MultiAgentUsageHint => "multi_agent_usage_hint",
            Self::ToolSchemas => "tool_schemas",
            Self::RequestUserInput => "request_user_input",
            Self::Wait => "wait",
            Self::TurnContribution => "turn_contribution",
            Self::DynamicHistory => "dynamic_history",
            Self::TaskState => "task_state",
            Self::RepositoryObservation => "repository_observation",
        }
    }
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum StableContextSlot {
    TurnContribution(usize),
    Repository,
    Apps,
    AppContext,
    Plugins,
    RecommendedPlugins,
    Environment,
    EnvironmentTime,
    Subagents,
    Permissions,
    ModelSwitch,
    Personality,
    DeveloperInstructions,
    MultiAgent,
    MultiAgentUsageHint,
    RootCoordinator,
    TaskState,
    RepositoryObservation,
}

impl StableContextSlot {
    fn kind(self) -> StableContextKind {
        match self {
            Self::TurnContribution(_) => StableContextKind::TurnContribution,
            Self::Repository => StableContextKind::Repository,
            Self::Apps => StableContextKind::DesktopApp,
            Self::AppContext => StableContextKind::AppContext,
            Self::Plugins => StableContextKind::Plugins,
            Self::RecommendedPlugins => StableContextKind::RecommendedPlugins,
            Self::Environment | Self::EnvironmentTime | Self::Subagents => {
                StableContextKind::Environment
            }
            Self::Permissions => StableContextKind::EnvironmentPermissions,
            Self::ModelSwitch => StableContextKind::ModelSwitch,
            Self::Personality => StableContextKind::Personality,
            Self::DeveloperInstructions => StableContextKind::DeveloperInstructions,
            Self::MultiAgent => StableContextKind::MultiAgent,
            Self::MultiAgentUsageHint => StableContextKind::MultiAgentUsageHint,
            Self::RootCoordinator => StableContextKind::RootCoordinator,
            Self::TaskState => StableContextKind::TaskState,
            Self::RepositoryObservation => StableContextKind::RepositoryObservation,
        }
    }

    fn semantic_key(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::TurnContribution(index) => format!("turn_contribution:{index}").into(),
            Self::Apps => "apps".into(),
            Self::EnvironmentTime => "environment_time".into(),
            Self::Subagents => "subagents".into(),
            Self::Repository
            | Self::AppContext
            | Self::Plugins
            | Self::RecommendedPlugins
            | Self::Environment
            | Self::Permissions
            | Self::ModelSwitch
            | Self::Personality
            | Self::DeveloperInstructions
            | Self::MultiAgent
            | Self::MultiAgentUsageHint
            | Self::RootCoordinator
            | Self::TaskState
            | Self::RepositoryObservation => self.kind().as_str().into(),
        }
    }

    /// Canonical ordering for the reusable model-visible prefix. Keep this
    /// independent from producer registration order so concurrent contributors
    /// and reconstructed histories yield the same prompt layout.
    fn canonical_order(self) -> u8 {
        match self {
            Self::TurnContribution(_) => 22,
            Self::Repository => 0,
            Self::DeveloperInstructions => 1,
            Self::RootCoordinator => 3,
            Self::MultiAgent => 4,
            Self::MultiAgentUsageHint => 5,
            Self::Permissions => 8,
            Self::Apps => 14,
            Self::Plugins => 15,
            Self::Personality => 16,
            Self::AppContext => 18,
            Self::ModelSwitch => 19,
            Self::Environment => 20,
            Self::RecommendedPlugins => 21,
            Self::Subagents => 23,
            Self::TaskState => 24,
            Self::RepositoryObservation => 25,
            Self::EnvironmentTime => 26,
        }
    }

    /// Turn-scoped manifests and runtime observations remain attached to the
    /// turn that introduced them. This preserves an unchanged request prefix
    /// across turns while a replacement still appears immediately before its
    /// corresponding user input.
    fn is_volatile(self) -> bool {
        self.keeps_only_latest_value() || matches!(
            self,
            Self::TaskState
                | Self::RepositoryObservation
                | Self::RecommendedPlugins
        )
    }

    /// Volatile slots whose sampling projection keeps only the latest value,
    /// with no turn or order gate and no snapshot history. An identical
    /// earlier occurrence already carries that value.
    fn keeps_only_latest_value(self) -> bool {
        matches!(
            self,
            Self::AppContext
                | Self::ModelSwitch
                | Self::Environment
                | Self::EnvironmentTime
                | Self::Subagents
        )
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
