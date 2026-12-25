//! Canonical reconstruction of persistent thread settings from rollout history.
//!
//! The reducer is deliberately presence-aware. Older rollout items only supply
//! fields they actually carried, while each `ThreadSettingsApplied` snapshot is
//! replayed in rollout order. Callers pass only the history prefix that belongs
//! to their resume or fork boundary, then remove fields covered by explicit
//! request or startup CLI overrides before applying the result.

use crate::config_types::Personality;
use crate::config_types::ReasoningSummary;
use crate::config_types::WindowsSandboxLevel;
use crate::models::ActivePermissionProfile;
use crate::models::PermissionProfile;
use crate::openai_models::ReasoningEffort;
use crate::protocol::AskForApproval;
use crate::protocol::EventMsg;
use crate::protocol::RolloutItem;
use crate::protocol::ThreadSettingsSnapshot;
use crate::protocol::TurnContextItem;
use codex_utils_absolute_path::AbsolutePathBuf;

/// Presence-aware persistent settings reconstructed from a rollout prefix.
///
/// Nullable settings use an outer `Option` for evidence and an inner `Option`
/// for the effective value. For example, `Some(None)` means a persisted event
/// explicitly cleared reasoning effort, while `None` means the history did not
/// supply reasoning effort at all.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PersistedThreadSettings {
    pub model: Option<String>,
    pub service_tier: Option<Option<String>>,
    pub developer_instructions: Option<Option<String>>,
    pub approval_policy: Option<AskForApproval>,
    pub permission_profile: Option<PermissionProfile>,
    pub active_permission_profile: Option<Option<ActivePermissionProfile>>,
    pub cwd: Option<AbsolutePathBuf>,
    pub workspace_roots: Option<Vec<AbsolutePathBuf>>,
    pub profile_workspace_roots: Option<Vec<AbsolutePathBuf>>,
    pub windows_sandbox_level: Option<WindowsSandboxLevel>,
    pub reasoning_effort: Option<Option<ReasoningEffort>>,
    pub reasoning_summary: Option<Option<ReasoningSummary>>,
    pub personality: Option<Option<Personality>>,
}

impl PersistedThreadSettings {
    /// Remove reconstructed values for fields supplied explicitly by a caller.
    /// The caller's already-loaded config therefore has final precedence.
    pub fn remove_explicit_overrides(&mut self, mask: &PersistedThreadSettingsOverrideMask) {
        fn clear<T>(field: &mut Option<T>, overridden: bool) {
            if overridden {
                *field = None;
            }
        }
        // Name every field of both structs, so a new setting without an
        // override decision does not compile.
        let Self {
            model,
            service_tier,
            developer_instructions,
            approval_policy,
            permission_profile,
            active_permission_profile,
            cwd,
            workspace_roots,
            profile_workspace_roots,
            windows_sandbox_level,
            reasoning_effort,
            reasoning_summary,
            personality,
        } = self;
        let PersistedThreadSettingsOverrideMask {
            model: model_overridden,
            service_tier: service_tier_overridden,
            developer_instructions: developer_instructions_overridden,
            approval_policy: approval_policy_overridden,
            permission_profile: permission_profile_overridden,
            active_permission_profile: active_permission_profile_overridden,
            cwd: cwd_overridden,
            workspace_roots: workspace_roots_overridden,
            profile_workspace_roots: profile_workspace_roots_overridden,
            windows_sandbox_level: windows_sandbox_level_overridden,
            reasoning_effort: reasoning_effort_overridden,
            reasoning_summary: reasoning_summary_overridden,
            personality: personality_overridden,
        } = *mask;
        clear(model, model_overridden);
        clear(service_tier, service_tier_overridden);
        clear(developer_instructions, developer_instructions_overridden);
        clear(approval_policy, approval_policy_overridden);
        clear(permission_profile, permission_profile_overridden);
        clear(active_permission_profile, active_permission_profile_overridden);
        clear(cwd, cwd_overridden);
        clear(workspace_roots, workspace_roots_overridden);
        clear(profile_workspace_roots, profile_workspace_roots_overridden);
        clear(windows_sandbox_level, windows_sandbox_level_overridden);
        clear(reasoning_effort, reasoning_effort_overridden);
        clear(reasoning_summary, reasoning_summary_overridden);
        clear(personality, personality_overridden);
    }
}

/// Persistent settings supplied explicitly by a resume/fork request or startup CLI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PersistedThreadSettingsOverrideMask {
    pub model: bool,
    pub service_tier: bool,
    pub developer_instructions: bool,
    pub approval_policy: bool,
    pub permission_profile: bool,
    pub active_permission_profile: bool,
    pub cwd: bool,
    pub workspace_roots: bool,
    pub profile_workspace_roots: bool,
    pub windows_sandbox_level: bool,
    pub reasoning_effort: bool,
    pub reasoning_summary: bool,
    pub personality: bool,
}

impl PersistedThreadSettingsOverrideMask {
    pub fn any(self) -> bool {
        self != Self::default()
    }
}

/// Stateful form of the canonical reducer, useful for live rollout projection.
#[derive(Clone, Debug, Default)]
pub struct PersistedThreadSettingsReducer {
    settings: PersistedThreadSettings,
    saw_initial_session_meta: bool,
    saw_authoritative_cwd: bool,
    /// Turn most recently started in rollout order.
    last_started_turn_id: Option<String>,
    /// Turn that had already started when the latest settings snapshot was
    /// acknowledged. Its context was frozen before that snapshot, so a
    /// `TurnContext` it commits later must not overwrite the snapshot.
    stale_turn_id: Option<String>,
}

impl PersistedThreadSettingsReducer {
    pub fn new(fallback: PersistedThreadSettings) -> Self {
        Self {
            settings: fallback,
            saw_initial_session_meta: false,
            saw_authoritative_cwd: false,
            last_started_turn_id: None,
            stale_turn_id: None,
        }
    }

    pub fn settings(&self) -> &PersistedThreadSettings {
        &self.settings
    }

    pub fn into_settings(self) -> PersistedThreadSettings {
        self.settings
    }

    /// Whether an incoming context can change settings in the current reducer
    /// state. An old context committed after a snapshot must not re-emit fields.
    pub fn accepts_turn_context(&self, turn: &TurnContextItem) -> bool {
        turn.turn_id.is_none() || turn.turn_id != self.stale_turn_id
    }

    /// Legacy turn contexts no longer supply cwd after a full settings snapshot.
    pub fn accepts_turn_context_cwd(&self) -> bool {
        !self.saw_authoritative_cwd
    }

    pub fn apply_item(&mut self, item: &RolloutItem) {
        match item {
            RolloutItem::SessionMeta(meta_line) if !self.saw_initial_session_meta => {
                self.saw_initial_session_meta = true;
                if !meta_line.meta.cwd.as_os_str().is_empty()
                    && let Ok(cwd) = AbsolutePathBuf::from_absolute_path(&meta_line.meta.cwd)
                {
                    self.settings.cwd = Some(cwd);
                }
            }
            RolloutItem::TurnContext(turn_context) => {
                // A turn's context is frozen when it starts but committed lazily,
                // so it can land after a settings snapshot acknowledged while the
                // turn was running. That context predates the snapshot.
                if self.accepts_turn_context(turn_context) {
                    self.apply_turn_context(turn_context);
                }
            }
            RolloutItem::EventMsg(EventMsg::ThreadSettingsApplied(event)) => {
                self.apply_snapshot(&event.thread_settings);
                self.stale_turn_id = self.last_started_turn_id.clone();
            }
            RolloutItem::EventMsg(EventMsg::TurnStarted(event)) => {
                self.last_started_turn_id = Some(event.turn_id.clone());
                self.stale_turn_id = None;
            }
            RolloutItem::SessionMeta(_)
            | RolloutItem::ToolManifest(_)
            | RolloutItem::ContextReplay { .. }
            | RolloutItem::SamplingBoundary(_)
            | RolloutItem::ReasoningGeneration(_)
            | RolloutItem::SessionDiagnostics(_)
            | RolloutItem::ResponseItem(_)
            | RolloutItem::InterAgentCommunicationMetadata { .. }
            | RolloutItem::Compacted(_)
            | RolloutItem::WorldState(_)
            | RolloutItem::AdditionalContextState { .. }
            | RolloutItem::EventMsg(_) => {}
        }
    }

    fn apply_turn_context(&mut self, turn_context: &TurnContextItem) {
        self.settings.model = Some(turn_context.model.clone());
        if let Some(effort) = turn_context.effort.as_ref() {
            self.settings.reasoning_effort = Some(effort.clone());
        }
        self.settings.approval_policy = Some(turn_context.approval_policy);
        if let Some(permission_profile) = turn_context.permission_profile.clone() {
            self.settings.permission_profile = Some(permission_profile);
        }
        if self.accepts_turn_context_cwd() {
            self.settings.cwd = Some(turn_context.cwd.clone());
        }
        if let Some(workspace_roots) = turn_context.workspace_roots.clone() {
            self.settings.workspace_roots = Some(workspace_roots);
        }
        if let Some(personality) = turn_context.personality {
            self.settings.personality = Some(personality);
        }
    }

    fn apply_snapshot(&mut self, snapshot: &ThreadSettingsSnapshot) {
        // Name every persisted field, so a new one cannot be dropped on resume unnoticed.
        let ThreadSettingsSnapshot {
            model,
            // Historical attribution, not a resumable setting; see codex-state.
            model_provider_id: _,
            service_tier,
            developer_instructions,
            approval_policy,
            permission_profile,
            active_permission_profile,
            workspace_roots,
            profile_workspace_roots,
            windows_sandbox_level,
            cwd,
            reasoning_effort,
            reasoning_summary,
            personality,
        } = snapshot;
        self.settings.model = Some(model.clone());
        if let Some(service_tier) = service_tier.as_ref() {
            self.settings.service_tier = Some(service_tier.clone());
        }
        if let Some(developer_instructions) = developer_instructions.as_ref() {
            self.settings.developer_instructions = Some(developer_instructions.clone());
        }
        self.settings.approval_policy = Some(*approval_policy);
        self.settings.permission_profile = Some(permission_profile.clone());
        if let Some(active_permission_profile) = active_permission_profile.as_ref() {
            self.settings.active_permission_profile = Some(active_permission_profile.clone());
        }
        self.settings.cwd = Some(cwd.clone());
        self.saw_authoritative_cwd = true;
        if let Some(workspace_roots) = workspace_roots.clone() {
            self.settings.workspace_roots = Some(workspace_roots);
        }
        if let Some(profile_workspace_roots) = profile_workspace_roots.clone() {
            self.settings.profile_workspace_roots = Some(profile_workspace_roots);
        }
        if let Some(windows_sandbox_level) = *windows_sandbox_level {
            self.settings.windows_sandbox_level = Some(windows_sandbox_level);
        }
        if let Some(reasoning_effort) = reasoning_effort.as_ref() {
            self.settings.reasoning_effort = Some(reasoning_effort.clone());
        }
        if let Some(reasoning_summary) = *reasoning_summary {
            self.settings.reasoning_summary = Some(reasoning_summary);
        }
        if let Some(personality) = *personality {
            self.settings.personality = Some(personality);
        }
    }
}

/// Reduce an exact rollout prefix into persistent thread settings.
///
/// `fallback` is used only for fields for which the supplied history has no
/// evidence. History records always overwrite it in rollout order.
pub fn reduce_persisted_thread_settings(
    items: &[RolloutItem],
    fallback: PersistedThreadSettings,
) -> PersistedThreadSettings {
    let mut reducer = PersistedThreadSettingsReducer::new(fallback);
    for item in items {
        reducer.apply_item(item);
    }
    reducer.into_settings()
}

