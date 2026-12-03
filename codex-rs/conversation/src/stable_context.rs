use crate::context::CollaborationModeInstructions;
use crate::context::ContextualUserFragment;
use crate::context::world_state::EnvironmentTimeState;
use crate::context::PersonalitySpecInstructions;
use crate::context::UserInstructions;
use crate::context::world_state::AgentsMdState;
use codex_protocol::ResponseItemId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::APPS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol::protocol::COLLABORATION_MODE_OPEN_TAG;
use codex_protocol::protocol::ENVIRONMENT_SKILLS_INSTRUCTIONS_CLOSE_TAG;
use codex_protocol::protocol::ENVIRONMENT_SKILLS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol::protocol::EXTENSION_SKILLS_INSTRUCTIONS_CLOSE_TAG;
use codex_protocol::protocol::EXTENSION_SKILLS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol::protocol::MULTI_AGENT_MODE_OPEN_TAG;
use codex_protocol::protocol::PLUGINS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol::protocol::SKILLS_INSTRUCTIONS_OPEN_TAG;
use codex_utils_output_truncation::approx_token_count;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

const STABLE_CONTEXT_CONTRACT_VERSION: u16 = 2;
const STABLE_CONTEXT_HASH_DOMAIN: &[u8] = b"codex.stable-context.component.v1";
const STABLE_CONTEXT_MANIFEST_HASH_DOMAIN: &[u8] = b"codex.stable-context.manifest.v1";
const SKILLS_USAGE_OPEN_TAG: &str = "<skills_usage_instructions>";
pub const SKILL_CATALOG_REMOVED: &str = "<skills_instructions state=\"removed\" />";
pub const SKILL_USAGE_REMOVED: &str = "<skills_usage_instructions state=\"removed\" />";
pub(crate) const PERMISSIONS_REMOVED: &str = "<permissions instructions state=\"removed\" />";
pub(crate) const COLLABORATION_REMOVED: &str = "<collaboration_mode state=\"removed\" />";
pub(crate) const ENVIRONMENT_REMOVED: &str = "<environment_context state=\"removed\" />";
pub(crate) const SUBAGENTS_REMOVED: &str = "<subagents_context state=\"removed\" />";
const SKILL_OPEN_TAG: &str = "<skill>";
const REPOSITORY_OPEN_TAG: &str = UserInstructions::OPEN_MARKER;
const REPOSITORY_CLOSE_TAG: &str = UserInstructions::CLOSE_MARKER;
const REPOSITORY_REMOVAL_NOTICE: &str = AgentsMdState::REMOVAL_NOTICE;
const LEGACY_REPOSITORY_OBSERVATION_BODY: &str =
    "<INSTRUCTIONS>\nThe previously provided instruction body is unchanged.\n</INSTRUCTIONS>";
const COLLABORATION_RESET_NOTICE: &str = CollaborationModeInstructions::RESET_INSTRUCTIONS;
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
const TRUSTED_STABLE_CONTEXT_ITEM_ID_PREFIX: &str = "msg_sctx_";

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

fn is_trusted_stable_context_id(id: &ResponseItemId) -> bool {
    id.as_str()
        .starts_with(TRUSTED_STABLE_CONTEXT_ITEM_ID_PREFIX)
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
            || id.as_str().starts_with("msg_compaction_summary_")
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

/// Resume-owned uncertainty, not a quoted warning or a provider-created message.
/// The enclosing stable-context namespace is already reserved at provider ingress.
pub fn is_unsettled_tool_recovery_notice(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { id: Some(id), role, .. }
        if role == "developer" && id.as_str().starts_with("msg_sctx_unsettled_tools_"))
}

pub fn is_trusted_selected_skill_item(item: &ResponseItem) -> bool {
    is_trusted_stable_context_item(item)
        && matches!(item, ResponseItem::Message { role, content, .. }
        if !content.is_empty() && content.iter().all(|part| {
            matches!(part, ContentItem::InputText { text }
                if classify_stable_text(role, text).is_some_and(|classification|
                    classification.slot == StableContextSlot::SelectedSkill))
        }))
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
    Collaboration,
    SkillUsage,
    SkillCatalog,
    SelectedSkill,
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
            Self::Collaboration => "collaboration",
            Self::SkillUsage => "skill_usage",
            Self::SkillCatalog => "skill_catalog",
            Self::SelectedSkill => "selected_skill",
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StableContextIdentity {
    pub contract_version: u16,
    pub semantic_id: String,
    pub content_hash: [u8; 32],
    pub serialized_bytes: u64,
    pub approx_tokens: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StableContextComponent {
    pub kind: StableContextKind,
    pub identity: StableContextIdentity,
    pub active: bool,
    pub disposition: StableContextDisposition,
    pub local_reused: bool,
}

/// Measured base policy and tool declarations, independent of mutable history.
/// These components describe the prompt; they do not supply instructions.
#[derive(Debug)]
pub struct RequestScaffoldPrefix(Vec<StableContextComponent>);

impl RequestScaffoldPrefix {
    pub fn new(
        model_slug: &str,
        base_instructions: &str,
        tool_schemas: &[u8],
        has_request_user_input: bool,
        has_wait: bool,
    ) -> Self {
        let mut components = Vec::with_capacity(4);
        components.push(base_component(model_slug, base_instructions));
        components.push(component_from_bytes(
            StableContextKind::ToolSchemas,
            "tool_schemas",
            tool_schemas,
            true,
            StableContextDisposition::Unchanged,
            None,
        ));
        static REQUEST_USER_INPUT: std::sync::OnceLock<StableContextComponent> =
            std::sync::OnceLock::new();
        static WAIT: std::sync::OnceLock<StableContextComponent> = std::sync::OnceLock::new();
        if has_request_user_input {
            let marker = REQUEST_USER_INPUT.get_or_init(|| {
                component_from_bytes(
                    StableContextKind::RequestUserInput,
                    "request_user_input_available",
                    b"request_user_input",
                    true,
                    StableContextDisposition::Unchanged,
                    Some((0, 0)),
                )
            });
            components.push(marker.clone());
        }
        if has_wait {
            let marker = WAIT.get_or_init(|| {
                component_from_bytes(
                    StableContextKind::Wait,
                    "wait_available",
                    b"wait",
                    true,
                    StableContextDisposition::Unchanged,
                    Some((0, 0)),
                )
            });
            components.push(marker.clone());
        }
        Self(components)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StableContextManifest {
    components: Arc<[StableContextComponent]>,
    // Transformation history is not an assembled-prompt component namespace.
    // Keep it separate so retired slots cannot overwrite active-tail identities.
    filtering_receipts: Arc<[StableContextComponent]>,
    fingerprint: [u8; 32],
    projection_enabled: bool,
    fail_open: bool,
}

impl StableContextManifest {
    pub fn components(&self) -> &[StableContextComponent] {
        &self.components
    }

    pub fn filtering_receipts(&self) -> &[StableContextComponent] {
        &self.filtering_receipts
    }

    pub fn with_filtering_receipts(mut self, receipts: Arc<[StableContextComponent]>) -> Self {
        self.filtering_receipts = receipts;
        self
    }

    /// Attach request-specific transformation receipts without copying them or
    /// making them part of the reusable scaffold identity.
    pub fn with_filtering_receipts_from(self, source: &Self) -> Self {
        self.with_filtering_receipts(Arc::clone(&source.filtering_receipts))
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }

    pub fn projection_enabled(&self) -> bool {
        self.projection_enabled
    }

    pub fn fail_open(&self) -> bool {
        self.fail_open
    }

    pub fn active_content_hash(&self, kind: StableContextKind) -> Option<[u8; 32]> {
        let mut matches = self
            .components
            .iter()
            .filter(|component| component.active && component.kind == kind);
        let hash = matches.next()?.identity.content_hash;
        matches.next().is_none().then_some(hash)
    }

    pub fn projected_bytes(&self) -> u64 {
        self.components
            .iter()
            .filter(|component| component.active)
            .map(|component| component.identity.serialized_bytes)
            .fold(0_u64, u64::saturating_add)
    }

    pub fn projected_tokens(&self) -> i64 {
        self.components
            .iter()
            .filter(|component| component.active)
            .map(|component| component.identity.approx_tokens)
            .fold(0_i64, i64::saturating_add)
    }

    pub fn with_local_reused(&self, local_reused: bool) -> Self {
        if self
            .components
            .iter()
            .all(|component| component.local_reused == local_reused)
        {
            return self.clone();
        }
        let mut components = self.components.to_vec();
        for component in &mut components {
            component.local_reused = local_reused;
        }
        Self {
            components: components.into(),
            fingerprint: self.fingerprint,
            filtering_receipts: Arc::clone(&self.filtering_receipts),
            projection_enabled: self.projection_enabled,
            fail_open: self.fail_open,
        }
    }

    /// Combine the invariant measurements with current context. The returned
    /// counts cover incoming history only. Its receipts attach at dispatch.
    pub fn with_request_scaffold(
        &self,
        repository: Option<([u8; 32], bool, bool)>,
        prefix: &RequestScaffoldPrefix,
        prefix_reused: bool,
    ) -> (Self, u64, i64) {
        let (history_bytes, history_tokens, signed_repository_tokens) = self
            .components
            .iter()
            .filter(|component| component.active)
            .fold((0_u64, 0_i64, false), |(bytes, tokens, signed_repo), component| {
                (
                    bytes.saturating_add(component.identity.serialized_bytes),
                    tokens.saturating_add(component.identity.approx_tokens),
                    signed_repo
                        || (component.identity.approx_tokens < 0
                            && component.kind == StableContextKind::Repository),
                )
            });
        // Repository identity replacement can reorder its components. The
        // order matters only for signed estimates under saturating addition.
        let history_tokens = if signed_repository_tokens && repository.is_some() {
            self.with_repository_identity(repository).projected_tokens()
        } else {
            history_tokens
        };
        let mut components = Vec::with_capacity(self.components.len() + prefix.0.len());
        components.extend(self.components.iter().cloned());
        if let Some(repository) = repository {
            apply_repository_identity(&mut components, repository);
        }
        components.extend(prefix.0.iter().cloned().map(|mut component| {
            component.local_reused = prefix_reused;
            component
        }));
        (
            Self::from_components(components, self.projection_enabled, self.fail_open),
            history_bytes,
            history_tokens,
        )
    }

    pub fn with_base_model(&self, model_slug: &str, base_instructions: &str) -> Self {
        let mut components = self.components.to_vec();
        components.push(base_component(model_slug, base_instructions));
        Self::from_components(components, self.projection_enabled, self.fail_open)
            .with_filtering_receipts(Arc::clone(&self.filtering_receipts))
    }

    pub fn with_repository_identity(
        &self,
        repository: Option<([u8; 32], bool, bool)>,
    ) -> Self {
        let Some(repository) = repository else {
            return self.clone();
        };
        let mut components = self.components.to_vec();
        apply_repository_identity(&mut components, repository);
        Self::from_components(components, self.projection_enabled, self.fail_open)
            .with_filtering_receipts(Arc::clone(&self.filtering_receipts))
    }

    pub fn add_component_bytes(
        &self,
        kind: StableContextKind,
        semantic_key: &str,
        bytes: &[u8],
    ) -> Self {
        let mut components = self.components.to_vec();
        components.push(component_from_bytes(
            kind,
            semantic_key,
            bytes,
            true,
            StableContextDisposition::Unchanged,
            None,
        ));
        Self::from_components(components, self.projection_enabled, self.fail_open)
            .with_filtering_receipts(Arc::clone(&self.filtering_receipts))
    }

    pub fn add_measured_component(
        &self,
        kind: StableContextKind,
        semantic_key: &str,
        identity_bytes: &[u8],
        serialized_bytes: u64,
        approx_tokens: i64,
    ) -> Self {
        let mut components = self.components.to_vec();
        let component = component_from_bytes(
            kind,
            semantic_key,
            identity_bytes,
            true,
            StableContextDisposition::Unchanged,
            Some((serialized_bytes, approx_tokens)),
        );
        components.push(component);
        Self::from_components(components, self.projection_enabled, self.fail_open)
            .with_filtering_receipts(Arc::clone(&self.filtering_receipts))
    }

    /// Inserts the request-dynamic history measurement without rebuilding the
    /// immutable stable-prefix identity. `DynamicHistory` is deliberately
    /// excluded from [`manifest_fingerprint`], so retaining the already-computed
    /// fingerprint and canonical component ordering is equivalent to
    /// `add_measured_component` while avoiding another stable-manifest hash.
    pub fn add_dynamic_history(
        &self,
        identity_bytes: &[u8],
        serialized_bytes: u64,
        approx_tokens: i64,
    ) -> Self {
        debug_assert!(
            self.components
                .iter()
                .all(|component| component.kind != StableContextKind::DynamicHistory),
            "request scaffold must not contain dynamic history"
        );
        let component = component_from_bytes(
            StableContextKind::DynamicHistory,
            "dynamic_history",
            identity_bytes,
            true,
            StableContextDisposition::Unchanged,
            Some((serialized_bytes, approx_tokens)),
        );
        let mut components = self.components.to_vec();
        let index = components
            .partition_point(|component| component.kind < StableContextKind::DynamicHistory);
        components.insert(index, component);
        Self {
            components: components.into(),
            fingerprint: self.fingerprint,
            filtering_receipts: Arc::clone(&self.filtering_receipts),
            projection_enabled: self.projection_enabled,
            fail_open: self.fail_open,
        }
    }

    fn from_components(
        mut components: Vec<StableContextComponent>,
        projection_enabled: bool,
        fail_open: bool,
    ) -> Self {
        // Preserve message order in the fingerprint; the component listing
        // remains sorted for stable diagnostics.
        let fingerprint = manifest_fingerprint(&components, projection_enabled, fail_open);
        components.sort_by(|left, right| {
            left.kind
                .cmp(&right.kind)
                .then_with(|| left.identity.semantic_id.cmp(&right.identity.semantic_id))
                .then_with(|| left.identity.content_hash.cmp(&right.identity.content_hash))
                .then_with(|| left.active.cmp(&right.active))
        });
        Self {
            components: components.into(),
            fingerprint,
            filtering_receipts: Arc::from([]),
            projection_enabled,
            fail_open,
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
    Collaboration,
    SkillUsage,
    SkillCatalog,
    ExtensionSkillCatalog,
    EnvironmentSkillCatalog,
    SelectedSkill,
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
            Self::Collaboration => StableContextKind::Collaboration,
            Self::SkillUsage => StableContextKind::SkillUsage,
            Self::SkillCatalog | Self::ExtensionSkillCatalog | Self::EnvironmentSkillCatalog => {
                StableContextKind::SkillCatalog
            }
            Self::SelectedSkill => StableContextKind::SelectedSkill,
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
        if let Self::TurnContribution(index) = self {
            return format!("turn_contribution:{index}").into();
        }
        let key = match self {
            Self::TurnContribution(_) => unreachable!(),
            Self::Repository => "repository",
            Self::Collaboration => "collaboration",
            Self::SkillUsage => "skill_usage",
            Self::SkillCatalog => "skill_catalog",
            Self::ExtensionSkillCatalog => "extension_skill_catalog",
            Self::EnvironmentSkillCatalog => "environment_skill_catalog",
            Self::SelectedSkill => "selected_skill",
            Self::Apps => "apps",
            Self::AppContext => "app_context",
            Self::Plugins => "plugins",
            Self::RecommendedPlugins => "recommended_plugins",
            Self::Environment => "environment",
            Self::EnvironmentTime => "environment_time",
            Self::Subagents => "subagents",
            Self::Permissions => "environment_permissions",
            Self::ModelSwitch => "model_switch",
            Self::Personality => "personality",
            Self::DeveloperInstructions => "developer_instructions",
            Self::MultiAgent => "multi_agent",
            Self::MultiAgentUsageHint => "multi_agent_usage_hint",
            Self::RootCoordinator => "root_coordinator",
            Self::TaskState => "task_state",
            Self::RepositoryObservation => "repository_observation",
        };
        key.into()
    }

    /// Canonical ordering for the reusable model-visible prefix. Keep this
    /// independent from producer registration order so concurrent contributors
    /// and reconstructed histories yield the same prompt layout.
    fn canonical_order(self) -> u8 {
        match self {
            Self::TurnContribution(_) => 22,
            Self::Repository => 0,
            Self::DeveloperInstructions => 1,
            Self::Collaboration => 2,
            Self::RootCoordinator => 3,
            Self::MultiAgent => 4,
            Self::MultiAgentUsageHint => 5,
            Self::Permissions => 8,
            Self::SkillUsage => 10,
            Self::SkillCatalog => 11,
            Self::ExtensionSkillCatalog => 12,
            Self::EnvironmentSkillCatalog => 13,
            Self::Apps => 14,
            Self::Plugins => 15,
            Self::Personality => 16,
            Self::SelectedSkill => 17,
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
        matches!(
            self,
            Self::SelectedSkill
                | Self::AppContext
                | Self::ModelSwitch
                | Self::Environment
                | Self::EnvironmentTime
                | Self::Subagents
                | Self::TaskState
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

    fn is_skill_catalog(self) -> bool {
        matches!(
            self,
            Self::SkillCatalog | Self::ExtensionSkillCatalog | Self::EnvironmentSkillCatalog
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct StableItemSignatureEntry<'a> {
    slot: StableContextSlot,
    role: &'a str,
    payload: &'a str,
    payload_state: StablePayload,
}

/// One classified section and the content items it occupies. A presence
/// marker and its following payload form a single section.
struct StableItemSection<'a> {
    entry: StableItemSignatureEntry<'a>,
    content: std::ops::Range<usize>,
}

pub(crate) fn stable_content_sections(
    item: &ResponseItem,
) -> Vec<(std::ops::Range<usize>, StableContextKind, &str)> {
    stable_item_signature(item)
        .unwrap_or_default()
        .into_iter()
        .map(|section| {
            (
                section.content,
                section.entry.slot.kind(),
                section.entry.payload,
            )
        })
        .collect()
}

fn stable_item_signature(item: &ResponseItem) -> Option<Vec<StableItemSection<'_>>> {
    match classify_stable_item(item) {
        StableItemState::Parsed(signature) if !signature.is_empty() => Some(signature),
        _ => None,
    }
}

enum StableItemState<'a> {
    Parsed(Vec<StableItemSection<'a>>),
    Ambiguous(HashSet<StableContextKind>),
}

fn classify_stable_item(item: &ResponseItem) -> StableItemState<'_> {
    let ResponseItem::Message { role, content, .. } = item else {
        return StableItemState::Parsed(Vec::new());
    };
    if !is_trusted_stable_context_item(item) {
        return StableItemState::Parsed(Vec::new());
    }
    let mut kinds = HashSet::new();
    let mut ambiguous = false;
    let mut signature = Vec::new();
    let mut content_index = 0;
    while let Some(content_item) = content.get(content_index) {
        let ContentItem::InputText { text } = content_item else {
            ambiguous = true;
            content_index += 1;
            continue;
        };
        let Some(classification) = classify_stable_text(role, text) else {
            if let Some(kind) = known_open_marker_kind(text)
                && !is_legacy_repository_observation(role, text)
            {
                kinds.insert(kind);
                ambiguous = true;
            }
            content_index += 1;
            continue;
        };
        kinds.insert(classification.slot.kind());
        let (payload, consumed) = match classification.payload {
            StablePayload::Inline | StablePayload::Removed => (text.as_str(), 1),
            StablePayload::FollowingText => {
                let Some(ContentItem::InputText { text }) = content.get(content_index + 1) else {
                    ambiguous = true;
                    content_index += 1;
                    continue;
                };
                (text.as_str(), 2)
            }
        };
        signature.push(StableItemSection {
            entry: StableItemSignatureEntry {
                slot: classification.slot,
                role,
                payload,
                payload_state: classification.payload,
            },
            content: content_index..content_index + consumed,
        });
        content_index += consumed;
    }
    if ambiguous && !kinds.is_empty() {
        StableItemState::Ambiguous(kinds)
    } else {
        StableItemState::Parsed(signature)
    }
}

/// Removes unchanged non-volatile stable sections that are already the latest
/// value of their slot in history. A full startup reinjection caused by one
/// changed fragment therefore appends only its changed and volatile sections;
/// an item with nothing left is removed. Unclassified content is retained;
/// untrusted or ambiguous items remain whole. Volatile sections stay turn-scoped.
pub fn filter_unchanged_stable_context_items(
    history: &[ResponseItem],
    candidates: Vec<ResponseItem>,
) -> Vec<ResponseItem> {
    filter_unchanged_sections(history, candidates, false, |slot| !slot.is_volatile())
}

/// A user-role replacement cannot revoke a source's earlier developer policy.
/// Withdraw at the old authority before delivering the lower-authority value.
pub fn turn_contribution_authority_retractions(
    history: &[ResponseItem],
    candidates: &[ResponseItem],
) -> Vec<String> {
    let downgraded = candidates
        .iter()
        .filter_map(stable_item_signature)
        .flatten()
        .filter_map(|section| match section.entry.slot {
            StableContextSlot::TurnContribution(index) if section.entry.role == "user" => Some(index),
            _ => None,
        })
        .collect::<HashSet<_>>();
    if downgraded.is_empty() {
        return Vec::new();
    }
    let mut latest = HashMap::new();
    for section in history.iter().filter_map(stable_item_signature).flatten() {
        if let StableContextSlot::TurnContribution(index) = section.entry.slot
            && downgraded.contains(&index)
        {
            latest.insert(index, section.entry);
        }
    }
    let mut indices = latest.into_iter().filter_map(|(index, entry)| {
        (entry.role == "developer"
            && entry.payload_state != StablePayload::Removed).then_some(index)
    }).collect::<Vec<_>>();
    indices.sort_unstable();
    indices.into_iter().map(turn_contribution_removal).collect()
}

/// Removes identical repeats from a whole sampling history before latest-wins
/// retirement. History keeps a repeated volatile section with its turn, but in
/// the request retirement would delete the original occurrence in favor of the
/// repeat and rewrite the cached prefix. Slots that keep only their latest
/// value therefore retain the original; turn-gated, order-gated and snapshot
/// slots keep their repeats.
pub(crate) fn filter_unchanged_sampling_context_items(
    items: Vec<ResponseItem>,
) -> Vec<ResponseItem> {
    filter_unchanged_sections(&[], items, true, |slot| {
        !slot.is_volatile() || slot.keeps_only_latest_value()
    })
}

const VERIFICATION_LEDGER_OPEN: &str = "<verification_ledger>";
const VERIFICATION_LEDGER_CLOSE: &str = "</verification_ledger>";

/// Ledger delivery receipts live in world state, not a latest-wins slot.
/// Deduplicate trusted standalone parts in place without retiring old revisions.
fn verification_ledger_updates(item: &ResponseItem) -> impl Iterator<Item = (usize, Option<&str>)> {
    let content = match item {
        ResponseItem::Message { role, content, .. }
            if role == "developer" && is_trusted_stable_context_item(item) =>
        {
            content.as_slice()
        }
        _ => &[],
    };
    let mut following_payload = false;
    content.iter().enumerate().filter_map(move |(index, part)| {
        if std::mem::take(&mut following_payload) {
            return None;
        }
        let ContentItem::InputText { text } = part else {
            return None;
        };
        if matches!(
            text.trim(),
            DEVELOPER_INSTRUCTIONS_PRESENT_MARKER | MULTI_AGENT_USAGE_HINT_PRESENT_MARKER
        ) {
            // A quoted ledger in another producer's payload is not a notice.
            following_payload = true;
            return None;
        }
        if text.starts_with(VERIFICATION_LEDGER_OPEN) {
            return Some((
                index,
                text.ends_with(VERIFICATION_LEDGER_CLOSE).then_some(text.as_str()),
            ));
        }
        let removal = text
            .strip_prefix("<world_state_removal>")?
            .strip_suffix("</world_state_removal>")?
            .trim_end();
        let (_, receipt) = removal.rsplit_once('\n')?;
        let receipt: serde_json::Value = serde_json::from_str(receipt).ok()?;
        (receipt["section_id"] == "verification_ledger").then_some((index, None))
    })
}

fn equivalent_verification_ledger_notices(previous: &str, candidate: &str) -> bool {
    fn normalize(notice: &str) -> Option<(&str, serde_json::Value)> {
        let (guidance, queue) = notice
            .strip_suffix(VERIFICATION_LEDGER_CLOSE)?
            .rsplit_once('\n')?;
        let mut queue: serde_json::Value = serde_json::from_str(queue).ok()?;
        for repository in queue.get_mut("repositories")?.as_array_mut()? {
            repository.as_object_mut()?.remove("recorded_at_ns");
        }
        Some((guidance, queue))
    }
    normalize(previous).is_some_and(|previous| normalize(candidate) == Some(previous))
}

fn has_trusted_repository_diff(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { role, content, .. }
        if role == "user" && is_trusted_stable_context_item(item)
            && content.iter().any(|part| matches!(part, ContentItem::InputText { text }
                if AgentsMdState::is_update_text(text))))
}

fn filter_unchanged_sections(
    history: &[ResponseItem],
    candidates: Vec<ResponseItem>,
    sampling: bool,
    filterable: impl Fn(StableContextSlot) -> bool,
) -> Vec<ResponseItem> {
    let mut pending_slots = HashSet::new();
    let mut wants_ledger = false;
    for item in &candidates {
        if let StableItemState::Parsed(signature) = classify_stable_item(item) {
            pending_slots.extend(signature.into_iter()
                .map(|section| section.entry.slot)
                .filter(|slot| filterable(*slot)));
        }
        wants_ledger |= verification_ledger_updates(item).next().is_some();
    }
    let mut latest = HashMap::<StableContextSlot, StableItemSignatureEntry>::new();
    let mut latest_ledger = None;
    for item in history.iter().rev() {
        if pending_slots.is_empty() && !wants_ledger {
            break;
        }
        if wants_ledger
            && let Some((_, notice)) = verification_ledger_updates(item).last()
        {
            latest_ledger = notice;
            wants_ledger = false;
        }
        if has_trusted_repository_diff(item) {
            pending_slots.remove(&StableContextSlot::Repository);
        }
        match classify_stable_item(item) {
            StableItemState::Parsed(signature) => {
                for section in signature.into_iter().rev() {
                    if pending_slots.remove(&section.entry.slot) {
                        latest.insert(section.entry.slot, section.entry);
                    }
                }
            }
            StableItemState::Ambiguous(kinds) => {
                pending_slots.retain(|slot| !kinds.contains(&slot.kind()));
            }
        }
    }

    let removed_content = candidates
        .iter()
        .map(|item| {
            let mut removed = Vec::new();
            let has_repository_diff = has_trusted_repository_diff(item);
            match classify_stable_item(item) {
                StableItemState::Parsed(signature) => for section in signature {
                    let slot = section.entry.slot;
                    // Compare against the value at this position, not the value
                    // before the message. A -> [B, A] must keep both updates.
                    if filterable(slot)
                        && !(has_repository_diff && slot == StableContextSlot::Repository)
                        && latest.get(&slot) == Some(&section.entry)
                    {
                        removed.push(section.content);
                    }
                    latest.insert(slot, section.entry);
                },
                StableItemState::Ambiguous(kinds) => latest.retain(|slot, _| !kinds.contains(&slot.kind())),
            }
            if has_repository_diff {
                latest.remove(&StableContextSlot::Repository);
            }
            for (index, notice) in verification_ledger_updates(item) {
                let duplicate = latest_ledger.zip(notice).is_some_and(|(previous, current)| {
                    // Persist timestamp changes verbatim: world state verifies
                    // retained delivery receipts against exact recorded text.
                    previous == current
                        || (sampling && equivalent_verification_ledger_notices(previous, current))
                });
                if duplicate {
                    removed.push(index..index + 1);
                } else {
                    latest_ledger = notice;
                }
            }
            removed
        })
        .collect::<Vec<_>>();
    candidates
        .into_iter()
        .zip(removed_content)
        .filter_map(|(mut item, removed)| {
            if removed.is_empty() {
                return Some(item);
            }
            let ResponseItem::Message { content, .. } = &mut item else {
                return Some(item);
            };
            // Section and ledger ranges may arrive out of order or overlap.
            // Mark their union before visiting content in order.
            let mut removed_parts = vec![false; content.len()];
            for range in removed {
                removed_parts[range].fill(true);
            }
            let mut keep = removed_parts.into_iter().map(|removed| !removed);
            content.retain(|_| keep.next().unwrap_or(true));
            (!content.is_empty()).then_some(item)
        })
        .collect()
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

/// Keep sent replacements and retractions in place until compaction. Only
/// duplicate selected skills are filtered here, including in the active turn:
/// deleting a duplicate only after the next user message rewrites a sent prefix.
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
            && !crate::compact::is_compaction_summary_item(item)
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

fn project_items(
    items: &[ResponseItem],
    occurrences: &[Occurrence],
    latest_real_user: Option<usize>,
    user_insertion_by_turn: &HashMap<&str, usize>,
    preserve_history: bool,
    retain_task_state_history: bool,
    collect_metadata: bool,
) -> (
    Option<StableContextEdits>,
    PositionedStableComponents,
    Option<PositionedStableComponents>,
) {
    let selected_skill_indexes =
        current_selected_skill_indexes(items, occurrences, latest_real_user, retain_task_state_history);
    let mut latest_by_slot = HashMap::<StableContextSlot, SlotOccurrences>::new();
    for (index, occurrence) in occurrences.iter().enumerate() {
        if occurrence.slot == StableContextSlot::SelectedSkill {
            continue;
        }
        latest_by_slot
            .entry(occurrence.slot)
            .and_modify(|summary| {
                if collect_metadata {
                    // A third or later occurrence is always Replaced. For two
                    // occurrences only differing payloads are Replaced.
                    summary.replaced = summary.has_prior
                        || occurrences[summary.latest].text(items) != occurrence.text(items);
                    summary.has_prior = true;
                }
                summary.latest = index;
            })
            .or_insert(SlotOccurrences {
                latest: index,
                has_prior: false,
                replaced: false,
            });
    }

    let collaboration_removed = latest_by_slot
        .get(&StableContextSlot::Collaboration)
        .map(|summary| &occurrences[summary.latest])
        .is_some_and(|occurrence| {
            marked_body_is(
                occurrence.text(items),
                COLLABORATION_MODE_OPEN_TAG,
                "</collaboration_mode>",
                COLLABORATION_RESET_NOTICE,
            )
        });
    let repository_removed = latest_by_slot
        .get(&StableContextSlot::Repository)
        .map(|summary| &occurrences[summary.latest])
        .is_some_and(|occurrence| {
            occurrence
                .text(items)
                .trim()
                .split_once("<INSTRUCTIONS>")
                .is_some_and(|(_, body)| {
                    body.strip_suffix(REPOSITORY_CLOSE_TAG)
                        .is_some_and(|body| body.trim() == REPOSITORY_REMOVAL_NOTICE)
                })
        });
    // Observation freshness describes the instruction body current at that
    // point. A later body replacement/removal supersedes the old observation,
    // but an observation must never retract the instruction slot itself.
    let repository_observation_current = latest_by_slot
        .get(&StableContextSlot::RepositoryObservation)
        .is_some_and(|observation| {
            latest_by_slot
                .get(&StableContextSlot::Repository)
                .is_none_or(|repository| observation.latest > repository.latest)
        });
    let developer_instructions_removed = latest_by_slot
        .get(&StableContextSlot::DeveloperInstructions)
        .map(|summary| &occurrences[summary.latest])
        .is_some_and(|occurrence| occurrence.explicitly_removed);
    let multi_agent_usage_hint_removed = latest_by_slot
        .get(&StableContextSlot::MultiAgentUsageHint)
        .map(|summary| &occurrences[summary.latest])
        .is_some_and(|occurrence| occurrence.explicitly_removed);
    let recommended_plugins_current = latest_by_slot
        .get(&StableContextSlot::RecommendedPlugins)
        .map(|summary| &occurrences[summary.latest])
        .is_some_and(|occurrence| {
            latest_real_user.is_none()
                || occurrence_matches_latest_user_turn(items, occurrence, latest_real_user)
        });

    let mut keep = HashSet::<(usize, usize)>::new();
    for (slot, summary) in &latest_by_slot {
        let occurrence = &occurrences[summary.latest];
        let should_keep = !occurrence.explicitly_removed
            && match slot {
                StableContextSlot::TurnContribution(_) => !occurrence.explicitly_removed,
                StableContextSlot::Repository => !repository_removed,
                StableContextSlot::RepositoryObservation => repository_observation_current,
                StableContextSlot::Collaboration => !collaboration_removed,
                StableContextSlot::DeveloperInstructions => !developer_instructions_removed,
                StableContextSlot::MultiAgentUsageHint => !multi_agent_usage_hint_removed,
                StableContextSlot::SkillUsage => !occurrence.explicitly_removed,
                slot if slot.is_skill_catalog() => !occurrence.explicitly_removed,
                StableContextSlot::RecommendedPlugins => recommended_plugins_current,
                _ => true,
            };
        if should_keep {
            keep.insert((occurrence.item_index, occurrence.content_index));
        }
    }
    for occurrence_index in &selected_skill_indexes {
        let occurrence = &occurrences[*occurrence_index];
        keep.insert((occurrence.item_index, occurrence.content_index));
    }
    if retain_task_state_history {
        // Sent replacement/retraction messages change effective authority, not
        // the acknowledged bytes before them. Collapse trusted slots only at
        // compaction, where the owner installs a new complete baseline.
        keep.extend(
            occurrences
                .iter()
                .filter(|occurrence| occurrence.slot != StableContextSlot::SelectedSkill)
                .map(|occurrence| (occurrence.item_index, occurrence.content_index)),
        );
    }

    let projected = if preserve_history && retain_task_state_history {
        // The sampling caller owns the normalized Vec. Return just the
        // removals and move every unaffected item into the shared prompt.
        let mut removals = HashMap::<usize, HashSet<usize>>::new();
        for occurrence in occurrences.iter().filter(|occurrence| !keep.contains(&occurrence.position())) {
            let parts = removals.entry(occurrence.item_index).or_default();
            parts.insert(occurrence.content_index);
            if let Some(payload) = occurrence.payload_content_index {
                parts.insert(payload);
            }
        }
        (!removals.is_empty()).then_some(StableContextEdits::DropHistoryParts(removals))
    } else if preserve_history {
        let occurrence_content = occurrence_content_keys(occurrences);
        let retained_content = occurrences
            .iter()
            .filter(|occurrence| keep.contains(&(occurrence.item_index, occurrence.content_index)))
            .flat_map(|occurrence| {
                std::iter::once((occurrence.item_index, occurrence.content_index)).chain(
                    occurrence
                        .payload_content_index
                        .map(|index| (occurrence.item_index, index)),
                )
            })
            .collect::<HashSet<_>>();
        Some(StableContextEdits::Replacement(
            items
                .iter()
                .enumerate()
                .filter_map(|(item_index, item)| {
                    let ResponseItem::Message { content, .. } = item else {
                        return Some(item.clone());
                    };
                    let keep_part = |content_index| {
                        let key = (item_index, content_index);
                        !occurrence_content.contains(&key) || retained_content.contains(&key)
                    };
                    let content = content
                        .iter()
                        .enumerate()
                        .filter(|(content_index, _)| keep_part(*content_index))
                        .map(|(_, part)| part.clone())
                        .collect::<Vec<_>>();
                    (!content.is_empty())
                        .then(|| projected_message(item, true, content))
                        .flatten()
                })
                .collect(),
        ))
    } else {
        let occurrence_content = occurrence_content_keys(occurrences);
        let mut reusable = Vec::<(StableContextSlot, usize, ResponseItem)>::new();
        let mut volatile = Vec::<(StableContextSlot, usize, ResponseItem)>::new();
        for (occurrence_index, occurrence) in occurrences.iter().enumerate() {
            let key = (occurrence.item_index, occurrence.content_index);
            if !keep.contains(&key) {
                continue;
            }
            let Some(item) = items.get(occurrence.item_index) else {
                continue;
            };
            let ResponseItem::Message { content, .. } = item else {
                continue;
            };
            // Presence markers and their payload form one trusted source.
            // Dropping the marker makes the projected payload unclassifiable.
            let end = occurrence
                .payload_content_index
                .unwrap_or(occurrence.content_index);
            let content = content[occurrence.content_index..=end].to_vec();
            let Some(projected_item) = projected_message(item, false, content) else {
                continue;
            };
            let target = if occurrence.slot.is_volatile() {
                &mut volatile
            } else {
                &mut reusable
            };
            target.push((occurrence.slot, occurrence_index, projected_item));
        }
        let sort_fragments = |fragments: &mut Vec<(StableContextSlot, usize, ResponseItem)>| {
            fragments.sort_by_key(|(slot, occurrence_index, _)| {
                (slot.canonical_order(), *occurrence_index)
            });
        };
        sort_fragments(&mut reusable);
        sort_fragments(&mut volatile);

        let mut ordinary = Vec::<(usize, ResponseItem)>::with_capacity(items.len());
        for (item_index, item) in items.iter().enumerate() {
            let ResponseItem::Message { content, .. } = item else {
                ordinary.push((item_index, item.clone()));
                continue;
            };
            let mut next_content = Vec::with_capacity(content.len());
            for (content_index, content_item) in content.iter().enumerate() {
                let key = (item_index, content_index);
                if occurrence_content.contains(&key) {
                    continue;
                }
                next_content.push(content_item.clone());
            }
            if next_content.is_empty() {
                continue;
            }
            if let Some(next_item) = projected_message(item, true, next_content) {
                ordinary.push((item_index, next_item));
            }
        }

        let mut projected = Vec::with_capacity(items.len() + reusable.len() + volatile.len());
        projected.extend(reusable.into_iter().map(|(_, _, item)| item));
        let mut volatile_by_item = HashMap::<usize, Vec<ResponseItem>>::new();
        for (_, occurrence_index, item) in volatile {
            let occurrence = &occurrences[occurrence_index];
            let item_index = volatile_user_insertion_index(
                occurrence,
                items,
                latest_real_user,
                user_insertion_by_turn,
            )
            .unwrap_or(occurrence.item_index);
            volatile_by_item.entry(item_index).or_default().push(item);
        }
        let mut ordinary = ordinary.into_iter().peekable();
        for item_index in 0..items.len() {
            if let Some(items) = volatile_by_item.remove(&item_index) {
                projected.extend(items);
            }
            while ordinary
                .peek()
                .is_some_and(|(ordinary_index, _)| *ordinary_index == item_index)
            {
                let Some((_, item)) = ordinary.next() else {
                    break;
                };
                projected.push(item);
            }
        }

        Some(StableContextEdits::Replacement(projected))
    };

    if !collect_metadata {
        return (projected, Vec::new(), None);
    }
    // History-preserving sampling removes only classified occurrences.
    // Measure retained sections from the original scan; deleting an unrelated
    // skill does not change the remaining section's role, payload or order.
    let measured_components = retain_task_state_history
        .then(|| analyze_unprojected(items, occurrences, true));
    let measured_component = |index: usize| {
        measured_components.as_ref().map_or_else(
            || unprojected_component(items, &occurrences[index], true),
            |components| components[index].clone(),
        )
    };
    let mut components = Vec::new();
    for (slot, summary) in latest_by_slot {
        let occurrence = &occurrences[summary.latest];
        let removed = occurrence.explicitly_removed
            || (slot == StableContextSlot::Repository && repository_removed)
            || (slot == StableContextSlot::Collaboration && collaboration_removed)
            || (slot == StableContextSlot::DeveloperInstructions && developer_instructions_removed)
            || (slot == StableContextSlot::MultiAgentUsageHint && multi_agent_usage_hint_removed);
        let gated = (slot == StableContextSlot::RecommendedPlugins && !recommended_plugins_current)
            || (slot == StableContextSlot::RepositoryObservation
                && !repository_observation_current);
        let mut component = measured_component(summary.latest);
        component.active = !removed && !gated;
        component.disposition = if removed {
            StableContextDisposition::Removed
        } else if gated {
            StableContextDisposition::Gated
        } else if summary.replaced {
            StableContextDisposition::Replaced
        } else {
            StableContextDisposition::Unchanged
        };
        component.identity.semantic_id = semantic_id(
            slot.kind(),
            &[
                slot.semantic_key().as_bytes(),
                occurrence.role(items).as_bytes(),
                occurrence.payload_state_key(),
                &component.identity.content_hash,
            ],
        );
        components.push((occurrence.position(), component));
    }
    for occurrence_index in selected_skill_indexes {
        let occurrence = &occurrences[occurrence_index];
        let mut component = measured_component(occurrence_index);
        component.disposition = StableContextDisposition::Unchanged;
        component.identity.semantic_id = semantic_id(
            StableContextKind::SelectedSkill,
            &[
                occurrence.turn_id(items).unwrap_or_default().as_bytes(),
                occurrence.role(items).as_bytes(),
                occurrence.payload_state_key(),
                &component.identity.content_hash,
            ],
        );
        components.push((occurrence.position(), component));
    }
    let retained_components = measured_components.map(|components| {
        occurrences.iter().zip(components).filter_map(|(occurrence, component)| {
            let position = occurrence.position();
            keep.contains(&position).then_some((position, component))
        }).collect()
    });
    (projected, components, retained_components)
}

fn projected_message(
    item: &ResponseItem,
    preserve_id: bool,
    content: Vec<ContentItem>,
) -> Option<ResponseItem> {
    let ResponseItem::Message {
        id,
        role,
        phase,
        internal_chat_message_metadata_passthrough,
        ..
    } = item
    else {
        return None;
    };
    let mut projected = ResponseItem::Message {
        id: if preserve_id { id.clone() } else { None },
        role: role.clone(),
        content,
        phase: phase.clone(),
        internal_chat_message_metadata_passthrough: internal_chat_message_metadata_passthrough
            .clone(),
    };
    // Splitting/reordering a trusted producer must not erase its origin.
    // Use the core marker rather than duplicating an occurrence's durable ID.
    if is_trusted_stable_context_item(item) {
        mark_trusted_stable_context_item(&mut projected);
    }
    Some(projected)
}

struct SlotOccurrences {
    latest: usize,
    has_prior: bool,
    replaced: bool,
}

fn occurrence_content_keys(occurrences: &[Occurrence]) -> HashSet<(usize, usize)> {
    occurrences
        .iter()
        .flat_map(|occurrence| {
            std::iter::once((occurrence.item_index, occurrence.content_index)).chain(
                occurrence
                    .payload_content_index
                    .map(|content_index| (occurrence.item_index, content_index)),
            )
        })
        .collect()
}

fn current_selected_skill_indexes(
    items: &[ResponseItem],
    occurrences: &[Occurrence],
    latest_real_user: Option<usize>,
    preserve_revisions: bool,
) -> Vec<usize> {
    // An interruption or turn-ID change is not task completion. Share the
    // conservative completion boundary with sampling and compaction; legacy
    // histories without accepted completion evidence retain their skills.
    let completed = crate::context_manager::completed_turn_boundary(items);
    let user_turn_id = latest_real_user.and_then(|index| items[index].turn_id());
    let mut selected = occurrences
        .iter()
        .enumerate()
        .filter(|(_, occurrence)| occurrence.slot == StableContextSlot::SelectedSkill)
        .filter(|(_, occurrence)| {
            completed.is_none_or(|boundary| occurrence.item_index >= boundary)
                || user_turn_id.is_some_and(|turn_id| occurrence.turn_id(items) == Some(turn_id))
        })
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    if selected.len() > 1 {
        let mut seen = HashSet::new();
        let mut latest = HashMap::new();
        let identity = |index: usize| {
            let occurrence = &occurrences[index];
            let ResponseItem::Message { role, .. } = &items[occurrence.item_index] else { return None; };
            // Only an owner-stamped, reserved message identity confers revision
            // authority. Skill contents or user-supplied lookalike tags cannot.
            let id = items[occurrence.item_index].id()?;
            let (source, revision) = id.as_str()
                .strip_prefix("msg_sctx_skill_revision_v1_")?.split_once('_')?;
            // ResponseItemId::new appends a unique suffix to the stamped
            // prefix. Keep accepting legacy unsuffixed identities as well.
            let revision = match revision.split_once('_') {
                Some((revision, suffix)) if uuid::Uuid::parse_str(suffix).is_ok() => revision,
                None => revision,
                _ => return None,
            };
            (source.len() == 24 && revision.len() == 64
                && source.bytes().chain(revision.bytes()).all(|byte| byte.is_ascii_hexdigit()))
                .then_some((role.as_str(), source))
        };
        if !preserve_revisions {
            for &index in &selected {
                if let Some(owner) = identity(index) { latest.insert(owner, index); }
            }
        }
        let mut delivered = HashMap::new();
        selected.retain(|&index| {
            let occurrence = &occurrences[index];
            let ResponseItem::Message { role, .. } = &items[occurrence.item_index] else {
                return false;
            };
            if let Some(owner) = identity(index) {
                if !preserve_revisions { return latest.get(&owner) == Some(&index); }
                // Consecutive equal reads deduplicate; v1 -> v2 -> v1 is a new
                // authoritative selection, not a duplicate of its first body.
                return delivered.insert(owner, occurrence.text(items)) != Some(occurrence.text(items));
            }
            // Legacy/foreign fragments without an owner identity stay independent.
            seen.insert((role.as_str(), occurrence.text(items)))
        });
    }
    selected
}

fn occurrence_matches_latest_user_turn(
    items: &[ResponseItem],
    occurrence: &Occurrence,
    latest_real_user: Option<usize>,
) -> bool {
    let Some(latest_real_user) = latest_real_user else {
        return false;
    };
    match items[latest_real_user].turn_id() {
        Some(turn_id) => occurrence.turn_id(items) == Some(turn_id),
        // Legacy histories without turn metadata cannot establish expiry safely.
        None => true,
    }
}

fn volatile_user_insertion_index(
    occurrence: &Occurrence,
    items: &[ResponseItem],
    latest_real_user: Option<usize>,
    user_insertion_by_turn: &HashMap<&str, usize>,
) -> Option<usize> {
    if let Some(turn_id) = occurrence.turn_id(items)
        && let Some(item_index) = user_insertion_by_turn.get(turn_id)
    {
        return Some(*item_index);
    }

    latest_real_user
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StablePayload {
    Inline,
    FollowingText,
    Removed,
}

#[derive(Clone, Copy, Debug)]
struct StableTextClassification {
    slot: StableContextSlot,
    payload: StablePayload,
}

impl StableTextClassification {
    const fn inline(slot: StableContextSlot) -> Self {
        Self {
            slot,
            payload: StablePayload::Inline,
        }
    }
}

fn classify_stable_text(role: &str, text: &str) -> Option<StableTextClassification> {
    for (expected_role, marker, slot) in [
        (
            "developer",
            PERMISSIONS_REMOVED,
            StableContextSlot::Permissions,
        ),
        (
            "developer",
            COLLABORATION_REMOVED,
            StableContextSlot::Collaboration,
        ),
        ("user", ENVIRONMENT_REMOVED, StableContextSlot::Environment),
        (
            "user",
            EnvironmentTimeState::REMOVED,
            StableContextSlot::EnvironmentTime,
        ),
        ("user", SUBAGENTS_REMOVED, StableContextSlot::Subagents),
    ] {
        if role == expected_role && text == marker {
            return Some(StableTextClassification {
                slot,
                payload: StablePayload::Removed,
            });
        }
    }

    if matches!(role, "developer" | "user")
        && let Some(rest) = text.strip_prefix("<turn_context_contribution index=\"")
        && let Some((index, suffix)) = rest.split_once('"')
        && let Ok(index) = index.parse::<usize>()
    {
        let payload = if suffix == " state=\"removed\" />" {
            StablePayload::Removed
        } else if suffix.starts_with(">\n") && suffix.ends_with("\n</turn_context_contribution>") {
            StablePayload::Inline
        } else {
            return None;
        };
        return Some(StableTextClassification {
            slot: StableContextSlot::TurnContribution(index),
            payload,
        });
    }
    if role == "user"
        && marked(text, REPOSITORY_OPEN_TAG, REPOSITORY_CLOSE_TAG)
        && !text.contains(LEGACY_REPOSITORY_OBSERVATION_BODY)
    {
        return Some(StableTextClassification::inline(
            StableContextSlot::Repository,
        ));
    }
    if matches!(role, "system" | "developer" | "user") && marked(text, SKILL_OPEN_TAG, "</skill>") {
        return Some(StableTextClassification::inline(
            StableContextSlot::SelectedSkill,
        ));
    }
    if role == "user" && marked(text, "<environment_context>", "</environment_context>") {
        return Some(StableTextClassification::inline(
            StableContextSlot::Environment,
        ));
    }
    if role == "user" && EnvironmentTimeState::matches_text(text) {
        return Some(StableTextClassification::inline(
            StableContextSlot::EnvironmentTime,
        ));
    }
    if role == "user" && marked(text, "<subagents_context>", "</subagents_context>") {
        return Some(StableTextClassification::inline(
            StableContextSlot::Subagents,
        ));
    }
    if role == "user" && marked(text, "<codex_task_state>", "</codex_task_state>") {
        return Some(StableTextClassification::inline(
            StableContextSlot::TaskState,
        ));
    }
    if role == "user" && marked(text, "<recommended_plugins>", "</recommended_plugins>") {
        return Some(StableTextClassification::inline(
            StableContextSlot::RecommendedPlugins,
        ));
    }
    // Catalog authority changed from policy to discovery data. Recognize old
    // developer records only to retire them when the new user catalog arrives.
    if matches!(role, "user" | "developer") {
        for (open, close, slot) in [
            (
                SKILLS_INSTRUCTIONS_OPEN_TAG,
                "</skills_instructions>",
                StableContextSlot::SkillCatalog,
            ),
            (
                EXTENSION_SKILLS_INSTRUCTIONS_OPEN_TAG,
                EXTENSION_SKILLS_INSTRUCTIONS_CLOSE_TAG,
                StableContextSlot::ExtensionSkillCatalog,
            ),
            (
                ENVIRONMENT_SKILLS_INSTRUCTIONS_OPEN_TAG,
                ENVIRONMENT_SKILLS_INSTRUCTIONS_CLOSE_TAG,
                StableContextSlot::EnvironmentSkillCatalog,
            ),
        ] {
            if marked(text, open, close) {
                return Some(StableTextClassification::inline(slot));
            }
        }
    }
    if role != "developer" {
        return None;
    }
    let trimmed = text.trim();
    for (marker, slot) in [
        (SKILL_CATALOG_REMOVED, StableContextSlot::SkillCatalog),
        (SKILL_USAGE_REMOVED, StableContextSlot::SkillUsage),
    ] {
        if trimmed == marker {
            return Some(StableTextClassification {
                slot,
                payload: StablePayload::Removed,
            });
        }
    }
    if marked(
        text,
        "<repository_observation>",
        "</repository_observation>",
    ) {
        return Some(StableTextClassification::inline(
            StableContextSlot::RepositoryObservation,
        ));
    }
    if trimmed == DEVELOPER_INSTRUCTIONS_PRESENT_MARKER {
        return Some(StableTextClassification {
            slot: StableContextSlot::DeveloperInstructions,
            payload: StablePayload::FollowingText,
        });
    }
    if trimmed == DEVELOPER_INSTRUCTIONS_REMOVED_MARKER {
        return Some(StableTextClassification {
            slot: StableContextSlot::DeveloperInstructions,
            payload: StablePayload::Removed,
        });
    }
    if trimmed == MULTI_AGENT_USAGE_HINT_PRESENT_MARKER {
        return Some(StableTextClassification {
            slot: StableContextSlot::MultiAgentUsageHint,
            payload: StablePayload::FollowingText,
        });
    }
    if trimmed == MULTI_AGENT_USAGE_HINT_REMOVED_MARKER {
        return Some(StableTextClassification {
            slot: StableContextSlot::MultiAgentUsageHint,
            payload: StablePayload::Removed,
        });
    }
    if text.trim_start().starts_with(ROOT_COORDINATOR_PREFIX) {
        return Some(StableTextClassification::inline(
            StableContextSlot::RootCoordinator,
        ));
    }
    [
        (
            ROOT_ORCHESTRATION_OPEN_TAG,
            ROOT_ORCHESTRATION_CLOSE_TAG,
            StableContextSlot::RootCoordinator,
        ),
        (
            COLLABORATION_MODE_OPEN_TAG,
            "</collaboration_mode>",
            StableContextSlot::Collaboration,
        ),
        (
            SKILLS_USAGE_OPEN_TAG,
            "</skills_usage_instructions>",
            StableContextSlot::SkillUsage,
        ),
        (
            SKILLS_INSTRUCTIONS_OPEN_TAG,
            "</skills_instructions>",
            StableContextSlot::SkillCatalog,
        ),
        (
            EXTENSION_SKILLS_INSTRUCTIONS_OPEN_TAG,
            EXTENSION_SKILLS_INSTRUCTIONS_CLOSE_TAG,
            StableContextSlot::ExtensionSkillCatalog,
        ),
        (
            ENVIRONMENT_SKILLS_INSTRUCTIONS_OPEN_TAG,
            ENVIRONMENT_SKILLS_INSTRUCTIONS_CLOSE_TAG,
            StableContextSlot::EnvironmentSkillCatalog,
        ),
        (
            APPS_INSTRUCTIONS_OPEN_TAG,
            "</apps_instructions>",
            StableContextSlot::Apps,
        ),
        (
            PLUGINS_INSTRUCTIONS_OPEN_TAG,
            "</plugins_instructions>",
            StableContextSlot::Plugins,
        ),
        (
            "<permissions instructions>",
            "</permissions instructions>",
            StableContextSlot::Permissions,
        ),
        (
            MULTI_AGENT_MODE_OPEN_TAG,
            "</multi_agent_mode>",
            StableContextSlot::MultiAgent,
        ),
        (
            "<app-context>",
            "</app-context>",
            StableContextSlot::AppContext,
        ),
        (
            "<model_switch>",
            "</model_switch>",
            StableContextSlot::ModelSwitch,
        ),
        (
            "<personality_spec>",
            "</personality_spec>",
            StableContextSlot::Personality,
        ),
    ]
    .into_iter()
    .find_map(|(open, close, slot)| {
        marked(text, open, close).then_some(StableTextClassification::inline(slot))
    })
}

// A legacy freshness notice has the repository envelope, but neither replaces
// the instruction body nor makes other repository fragments ambiguous.
fn is_legacy_repository_observation(role: &str, text: &str) -> bool {
    if role != "user" {
        return false;
    }
    let Some(envelope) = text
        .trim()
        .strip_prefix(REPOSITORY_OPEN_TAG)
        .and_then(|text| text.strip_suffix(LEGACY_REPOSITORY_OBSERVATION_BODY))
        .and_then(|text| text.strip_suffix("\n\n"))
    else {
        return false;
    };
    let heading = if let Some((heading, observation)) =
        envelope.split_once("\n\n<AGENTS_MD_OBSERVATION>\n")
    {
        let Some(observation) = observation.strip_suffix("\n</AGENTS_MD_OBSERVATION>") else {
            return false;
        };
        if observation.contains(['<', '>']) {
            return false;
        }
        heading
    } else {
        envelope
    };
    heading.is_empty()
        || heading.strip_prefix(" for ").is_some_and(|directory| {
            !directory.is_empty() && !directory.contains(['<', '>'])
        })
}

fn known_open_marker_kind(text: &str) -> Option<StableContextKind> {
    [
        (REPOSITORY_OPEN_TAG, StableContextKind::Repository),
        (
            ROOT_ORCHESTRATION_OPEN_TAG,
            StableContextKind::RootCoordinator,
        ),
        (
            COLLABORATION_MODE_OPEN_TAG,
            StableContextKind::Collaboration,
        ),
        (SKILLS_USAGE_OPEN_TAG, StableContextKind::SkillUsage),
        (
            SKILLS_INSTRUCTIONS_OPEN_TAG,
            StableContextKind::SkillCatalog,
        ),
        (
            EXTENSION_SKILLS_INSTRUCTIONS_OPEN_TAG,
            StableContextKind::SkillCatalog,
        ),
        (
            ENVIRONMENT_SKILLS_INSTRUCTIONS_OPEN_TAG,
            StableContextKind::SkillCatalog,
        ),
        (SKILL_OPEN_TAG, StableContextKind::SelectedSkill),
        ("<environment_context>", StableContextKind::Environment),
        ("<environment_time>", StableContextKind::Environment),
        ("<subagents_context>", StableContextKind::Environment),
        ("<codex_task_state>", StableContextKind::TaskState),
        (
            "<repository_observation>",
            StableContextKind::RepositoryObservation,
        ),
        (
            "<recommended_plugins>",
            StableContextKind::RecommendedPlugins,
        ),
        (APPS_INSTRUCTIONS_OPEN_TAG, StableContextKind::DesktopApp),
        ("<app-context>", StableContextKind::AppContext),
        (PLUGINS_INSTRUCTIONS_OPEN_TAG, StableContextKind::Plugins),
        (
            "<permissions instructions>",
            StableContextKind::EnvironmentPermissions,
        ),
        (MULTI_AGENT_MODE_OPEN_TAG, StableContextKind::MultiAgent),
        (
            "<configured_developer_instructions",
            StableContextKind::DeveloperInstructions,
        ),
        (
            "<turn_context_contribution",
            StableContextKind::TurnContribution,
        ),
        (
            "<multi_agent_usage_hint",
            StableContextKind::MultiAgentUsageHint,
        ),
        ("<model_switch>", StableContextKind::ModelSwitch),
        ("<personality_spec>", StableContextKind::Personality),
    ]
    .into_iter()
    .find_map(|(marker, kind)| text.trim_start().starts_with(marker).then_some(kind))
}

fn stable_identity_sections(
    text: Option<&str>,
    present_marker: &str,
    removed_marker: &str,
) -> Vec<String> {
    match text.filter(|text| !text.is_empty()) {
        Some(text) => vec![present_marker.to_string(), text.to_string()],
        None => vec![removed_marker.to_string()],
    }
}

/// Removal markers that would retract a slot `history` currently represents as
/// present. Any other lone removal marker retracts nothing and is noise.
pub fn retractable_markers(history: &[ResponseItem]) -> Vec<&'static str> {
    let mut slots = [
        (StableContextSlot::DeveloperInstructions, DEVELOPER_INSTRUCTIONS_REMOVED_MARKER, None),
        (StableContextSlot::MultiAgentUsageHint, MULTI_AGENT_USAGE_HINT_REMOVED_MARKER, None),
        (StableContextSlot::SkillCatalog, SKILL_CATALOG_REMOVED, None),
        (StableContextSlot::SkillUsage, SKILL_USAGE_REMOVED, None),
    ];
    for item in history.iter().rev() {
        if slots.iter().all(|(_, _, present)| present.is_some()) {
            break;
        }
        match classify_stable_item(item) {
            StableItemState::Parsed(signature) => {
                for section in signature.into_iter().rev() {
                    if let Some((_, _, present)) = slots.iter_mut().find(|(slot, _, _)| *slot == section.entry.slot) {
                        present.get_or_insert(section.entry.payload_state != StablePayload::Removed);
                    }
                }
            }
            StableItemState::Ambiguous(kinds) => {
                for (slot, _, present) in &mut slots {
                    if kinds.contains(&slot.kind()) {
                        // Unknown effective value: retain an explicit retraction.
                        present.get_or_insert(true);
                    }
                }
            }
        }
    }
    slots.into_iter().filter_map(|(_, marker, present)| present.unwrap_or(false).then_some(marker)).collect()
}

pub fn disabled_builtin_retractions(
    history: &[ResponseItem],
    permissions: bool,
    collaboration: bool,
    environment: bool,
    personality: bool,
) -> Vec<ResponseItem> {
    let mut latest = HashMap::new();
    let mut ambiguous = HashSet::new();
    for item in history {
        match classify_stable_item(item) {
            StableItemState::Parsed(signature) => {
                for section in signature {
                    ambiguous.remove(&section.entry.slot.kind());
                    latest.insert(section.entry.slot, section.entry);
                }
            }
            StableItemState::Ambiguous(kinds) => ambiguous.extend(kinds),
        }
    }
    let personality_reset = PersonalitySpecInstructions::reset().render();
    [
        (
            permissions,
            "developer",
            StableContextSlot::Permissions,
            PERMISSIONS_REMOVED,
        ),
        (
            collaboration,
            "developer",
            StableContextSlot::Collaboration,
            COLLABORATION_REMOVED,
        ),
        (
            environment,
            "user",
            StableContextSlot::Environment,
            ENVIRONMENT_REMOVED,
        ),
        (
            environment,
            "user",
            StableContextSlot::EnvironmentTime,
            EnvironmentTimeState::REMOVED,
        ),
        (
            environment,
            "user",
            StableContextSlot::Subagents,
            SUBAGENTS_REMOVED,
        ),
        (
            personality,
            "developer",
            StableContextSlot::Personality,
            personality_reset.as_str(),
        ),
    ]
    .into_iter()
    .filter(|&(enabled, _role, slot, marker)| {
        !enabled && (ambiguous.contains(&slot.kind()) || latest.get(&slot).is_some_and(|entry|
            entry.payload != marker || entry.payload_state == StablePayload::FollowingText))
    })
    .map(|(_enabled, role, _slot, marker)| {
        let mut item = ResponseItem::Message {
            id: None,
            role: role.into(),
            content: vec![ContentItem::InputText {
                text: marker.into(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        };
        mark_trusted_stable_context_item(&mut item);
        item
    })
    .collect()
}

/// True when identity sections are only a removal marker that retracts nothing.
pub fn is_redundant_retraction(sections: &[String], retractable: &[&str]) -> bool {
    matches!(
        sections,
        [marker] if (marker == DEVELOPER_INSTRUCTIONS_REMOVED_MARKER
            || marker == MULTI_AGENT_USAGE_HINT_REMOVED_MARKER)
            && !retractable.contains(&marker.as_str())
    )
}

pub fn configured_developer_instructions_sections(text: Option<&str>) -> Vec<String> {
    stable_identity_sections(
        text,
        DEVELOPER_INSTRUCTIONS_PRESENT_MARKER,
        DEVELOPER_INSTRUCTIONS_REMOVED_MARKER,
    )
}

pub fn multi_agent_usage_hint_sections(text: Option<&str>) -> Vec<String> {
    stable_identity_sections(
        text.map(|text| {
            format!(
                "{text}\n\nTool availability does not authorize spawning agents. The active <multi_agent_mode> and its applicable instructions govern whether delegation is allowed."
            )
        })
        .as_deref(),
        MULTI_AGENT_USAGE_HINT_PRESENT_MARKER,
        MULTI_AGENT_USAGE_HINT_REMOVED_MARKER,
    )
}

pub fn is_multi_agent_usage_hint_item(item: &ResponseItem) -> bool {
    let ResponseItem::Message { role, content, .. } = item else {
        return false;
    };
    let Some(ContentItem::InputText { text }) = content.first() else {
        return false;
    };
    role == "developer"
        && matches!(
            text.trim(),
            MULTI_AGENT_USAGE_HINT_PRESENT_MARKER | MULTI_AGENT_USAGE_HINT_REMOVED_MARKER
        )
}

fn marked(text: &str, open: &str, close: &str) -> bool {
    let text = text.trim();
    text.starts_with(open) && text.ends_with(close)
}

fn marked_body_is(text: &str, open: &str, close: &str, expected: &str) -> bool {
    text.trim()
        .strip_prefix(open)
        .and_then(|body| body.strip_suffix(close))
        .is_some_and(|body| body.trim() == expected)
}

fn apply_repository_identity(
    components: &mut [StableContextComponent],
    (identity, local_reused, semantic_replacement): ([u8; 32], bool, bool),
) {
    let semantic_id = format!("repository:v1:{}", short_hash(&identity));
    for component in components {
        if component.kind == StableContextKind::Repository && component.active {
            component.identity.semantic_id.clone_from(&semantic_id);
            component.local_reused = local_reused;
            if semantic_replacement {
                component.disposition = StableContextDisposition::Replaced;
            }
        }
    }
}

fn component_from_text(
    kind: StableContextKind,
    semantic_key: &str,
    text: &str,
    active: bool,
    disposition: StableContextDisposition,
) -> StableContextComponent {
    component_from_bytes(
        kind,
        semantic_key,
        text.as_bytes(),
        active,
        disposition,
        None,
    )
}

fn base_component(model_slug: &str, base_instructions: &str) -> StableContextComponent {
    let mut component = component_from_text(
        StableContextKind::BaseModel,
        "base_model",
        base_instructions,
        true,
        StableContextDisposition::Unchanged,
    );
    component.identity.semantic_id = semantic_id(
        StableContextKind::BaseModel,
        &[model_slug.as_bytes(), &component.identity.content_hash],
    );
    component
}

fn component_from_bytes(
    kind: StableContextKind,
    semantic_key: &str,
    bytes: &[u8],
    active: bool,
    disposition: StableContextDisposition,
    measurement: Option<(u64, i64)>,
) -> StableContextComponent {
    let content_hash: [u8; 32] = Sha256::digest(bytes).into();
    let (serialized_bytes, approx_tokens) = measurement.unwrap_or_else(|| {
        (
            u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            i64::try_from(approx_token_count(
                std::str::from_utf8(bytes).unwrap_or_default(),
            ))
            .unwrap_or(i64::MAX),
        )
    });
    StableContextComponent {
        kind,
        identity: StableContextIdentity {
            contract_version: STABLE_CONTEXT_CONTRACT_VERSION,
            semantic_id: semantic_id(kind, &[semantic_key.as_bytes(), &content_hash]),
            content_hash,
            serialized_bytes,
            approx_tokens,
        },
        active,
        disposition,
        local_reused: false,
    }
}

fn semantic_id(kind: StableContextKind, parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(STABLE_CONTEXT_HASH_DOMAIN);
    hasher.update(STABLE_CONTEXT_CONTRACT_VERSION.to_be_bytes());
    hasher.update(kind.as_str().as_bytes());
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    format!("{}:v1:{}", kind.as_str(), short_hash(&digest))
}

fn manifest_fingerprint(
    components: &[StableContextComponent],
    projection_enabled: bool,
    fail_open: bool,
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(STABLE_CONTEXT_MANIFEST_HASH_DOMAIN);
    hasher.update([u8::from(projection_enabled), u8::from(fail_open)]);
    for component in components {
        if component.kind == StableContextKind::DynamicHistory {
            continue;
        }
        hasher.update(component.kind.as_str().as_bytes());
        hasher.update(component.identity.semantic_id.as_bytes());
        hasher.update(component.identity.content_hash);
        hasher.update([u8::from(component.active)]);
    }
    hasher.finalize().into()
}

pub fn short_hash(hash: &[u8; 32]) -> String {
    hash[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

