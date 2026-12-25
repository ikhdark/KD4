use super::*;
use codex_model_provider::SharedModelProvider;
use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::ValidationAttempt;

#[derive(Clone)]
pub(crate) struct SessionConfiguration {
    pub(in crate::session) provider: SharedModelProvider,

    pub(in crate::session) model: String,
    pub(in crate::session) model_reasoning_effort: Option<ReasoningEffortConfig>,
    pub(in crate::session) model_reasoning_summary: Option<ReasoningSummaryConfig>,
    /// Unset workers follow the root; a concrete value, including `default`,
    /// is a persistent thread-local override.
    pub(in crate::session) service_tier: Option<String>,
    pub(in crate::session) validation_mode: codex_protocol::validation::ValidationMode,
    pub(in crate::session) validation_root_turn: Option<(String, String)>,
    pub(in crate::session) validation_attempts: Vec<ValidationAttempt>,

    /// Developer instructions that supplement the base instructions.
    pub(in crate::session) developer_instructions: Option<String>,

    /// Personality preference for the model.
    pub(in crate::session) personality: Option<Personality>,

    /// Base instructions for the session.
    pub(in crate::session) base_instructions: String,

    /// Compact prompt override.

    /// When to escalate for approval for execution
    pub(in crate::session) approval_policy: Constrained<AskForApproval>,
    /// Permission profile state for the session. Keep the constrained profile,
    /// active profile id, and profile-defined workspace roots in sync by using
    /// the methods below instead of mutating the fields independently.
    pub(in crate::session) permission_profile_state: PermissionProfileState,
    pub(in crate::session) windows_sandbox_level: WindowsSandboxLevel,

    /// Sticky thread-level host-native working directory.
    pub(in crate::session) cwd: AbsolutePathBuf,
    /// Thread-scoped runtime workspace roots for materializing symbolic
    /// workspace permissions at session runtime.
    pub(in crate::session) workspace_roots: Vec<AbsolutePathBuf>,
    /// Directory containing all Codex state for this session.
    pub(in crate::session) codex_home: AbsolutePathBuf,
    /// Optional user-facing name for the thread, updated during the session.
    pub(in crate::session) thread_name: Option<String>,

    // TODO(pakrym): Remove config from here
    pub(in crate::session) original_config_do_not_use: Arc<Config>,
    /// Optional service name tag for session metrics.
    pub(in crate::session) metrics_service_name: Option<String>,
    pub(in crate::session) app_server_client_name: Option<String>,
    pub(in crate::session) app_server_client_version: Option<String>,
    /// Source of the session (cli, vscode, exec, mcp, ...)
    pub(in crate::session) session_source: SessionSource,
    /// Immediate history source copied into this thread, when this thread was forked.
    pub(in crate::session) forked_from_thread_id: Option<ThreadId>,
    /// Immediate control/spawn parent for this thread, when it has one.
    pub(in crate::session) parent_thread_id: Option<ThreadId>,
    /// Optional analytics source classification for this thread.
    pub(in crate::session) thread_source: Option<ThreadSource>,
    /// Effective originator used for this thread's Responses requests and analytics events.
    pub(in crate::session) originator: String,
    pub(in crate::session) dynamic_tools: Vec<DynamicToolSpec>,
}

impl SessionConfiguration {
    pub(in crate::session) fn cwd(&self) -> &AbsolutePathBuf {
        &self.cwd
    }

    /// Replace only roots tied to the former cwd. Preserve first occurrence
    /// order when the new cwd was also an explicit root.
    pub(crate) fn retarget_workspace_roots(
        roots: &mut Vec<AbsolutePathBuf>,
        previous_cwd: &AbsolutePathBuf,
        cwd: &AbsolutePathBuf,
    ) {
        let mut seen = std::collections::HashSet::new();
        roots.retain_mut(|root| {
            if root == previous_cwd {
                root.clone_from(cwd);
            }
            seen.insert(root.clone())
        });
    }

    pub(crate) fn permission_profile_snapshot(
        profile: PermissionProfile,
        active: Option<ActivePermissionProfile>,
        profile_roots: Option<Vec<AbsolutePathBuf>>,
    ) -> crate::config::PermissionProfileSnapshot {
        use crate::config::PermissionProfileSnapshot;

        match active {
            Some(active) => PermissionProfileSnapshot::active_with_profile_workspace_roots(
                profile,
                active,
                profile_roots.unwrap_or_default(),
            ),
            None => PermissionProfileSnapshot::from_session_snapshot(profile, None),
        }
    }

    pub(crate) fn codex_home(&self) -> &AbsolutePathBuf {
        &self.codex_home
    }

    pub(in crate::session) fn permission_profile(&self) -> PermissionProfile {
        self.permission_profile_state.permission_profile().clone()
    }

    pub(in crate::session) fn active_permission_profile(&self) -> Option<ActivePermissionProfile> {
        self.permission_profile_state.active_permission_profile()
    }

    pub(in crate::session) fn profile_workspace_roots(&self) -> &[AbsolutePathBuf] {
        self.permission_profile_state.profile_workspace_roots()
    }

    pub(in crate::session) fn apply_permission_profile_to_permissions(
        &self,
        permissions: &mut crate::config::Permissions,
    ) {
        permissions.set_permission_profile_state(self.permission_profile_state.clone());
    }

    pub(in crate::session) fn thread_config_snapshot(&self) -> ThreadConfigSnapshot {
        ThreadConfigSnapshot {
            model: self.model.clone(),
            service_tier: self.service_tier.clone(),
            developer_instructions: self.developer_instructions.clone(),
            approval_policy: self.approval_policy.value(),
            permission_profile: self.permission_profile(),
            active_permission_profile: self.active_permission_profile(),
            windows_sandbox_level: self.windows_sandbox_level,
            cwd: self.cwd.clone(),
            workspace_roots: self.workspace_roots.clone(),
            profile_workspace_roots: self.profile_workspace_roots().to_vec(),
            reasoning_effort: self.model_reasoning_effort.clone(),
            reasoning_summary: self.model_reasoning_summary,
            personality: self.personality,
            session_source: self.session_source.clone(),
            forked_from_thread_id: self.forked_from_thread_id,
            parent_thread_id: self.parent_thread_id,
            thread_source: self.thread_source.clone(),
            originator: self.originator.clone(),
        }
    }

    pub(crate) async fn inherited_effort_for_model(
        models_manager: &SharedModelsManager,
        config: &Config,
        model: &str,
        effort: &ReasoningEffortConfig,
    ) -> CodexResult<Option<ReasoningEffortConfig>> {
        let info = models_manager
            .get_model_info(model, &config.to_models_manager_config(), config.http_client_factory())
            .await?;
        Ok(Self::compatible_inherited_effort(&info, effort))
    }

    /// Validate the wire value, but retain the picker selection (including Ultra)
    /// when it is compatible with the new model.
    pub(in crate::session) fn compatible_inherited_effort(
        info: &ModelInfo,
        effort: &ReasoningEffortConfig,
    ) -> Option<ReasoningEffortConfig> {
        let wire = crate::client::request_effort_for_model(info, Some(effort.clone()));
        crate::client::validate_request_effort_for_model(info, wire.as_ref())
            .is_ok()
            .then(|| effort.clone())
    }

    /// The effort clients are told. It echoes the picker selection, not Ultra's internal
    /// sampling effort. Preserve the legacy fallback for unsupported settings.
    pub(in crate::session) fn selected_effort(
        info: &ModelInfo,
        configured: Option<&ReasoningEffortConfig>,
    ) -> Option<ReasoningEffortConfig> {
        match configured.or(info.default_reasoning_level.as_ref()) {
            Some(effort) if info.supported_reasoning_levels.iter()
                .any(|level| &level.effort == effort) => Some(effort.clone()),
            _ => crate::client::request_effort_for_model(info, configured.cloned()),
        }
    }

    pub(in crate::session) async fn resolve_model_switch(
        &self,
        models_manager: &SharedModelsManager,
        updates: &mut SessionSettingsUpdate,
    ) -> ConstraintResult<()> {
        if let Some(model) = &updates.model
            && model != &self.model
            && updates.reasoning_effort.is_none()
            && let Some(effort) = &self.model_reasoning_effort
        {
            let inherited = Self::inherited_effort_for_model(
                models_manager,
                &self.original_config_do_not_use,
                model,
                effort,
            )
            .await
            .map_err(|error| codex_config::ConstraintError::UpdateRejected {
                reason: error.to_string(),
            })?;
            updates.reasoning_effort = Some(inherited);
        }
        Ok(())
    }

    pub(crate) async fn apply_async(
        &self,
        updates: SessionSettingsUpdate,
    ) -> ConstraintResult<Self> {
        let configuration = self.clone();
        tokio::task::spawn_blocking(move || configuration.apply(&updates))
            .await
            .map_err(|error| codex_config::ConstraintError::UpdateRejected {
                reason: format!("session settings projection worker failed: {error}"),
            })?
    }

    pub(crate) fn apply(&self, updates: &SessionSettingsUpdate) -> ConstraintResult<Self> {
        let mut next_configuration = self.clone();
        if let Some(model) = &updates.model {
            next_configuration.model.clone_from(model);
        }
        if let Some(effort) = &updates.reasoning_effort {
            next_configuration.model_reasoning_effort.clone_from(effort);
        }
        if let Some(summary) = updates.reasoning_summary {
            next_configuration.model_reasoning_summary = Some(summary);
        }
        if let Some(validation_mode) = updates.validation_mode {
            next_configuration.validation_mode = validation_mode;
        }
        if let Some(service_tier) = updates.service_tier.clone() {
            next_configuration.service_tier = match service_tier {
                Some(service_tier) => Some(
                    ServiceTier::from_request_value(&service_tier)
                        .map_or(service_tier, |service_tier| {
                            service_tier.request_value().to_string()
                        }),
                ),
                None => Some(SERVICE_TIER_DEFAULT_REQUEST_VALUE.to_string()),
            };
        }
        if let Some(personality) = updates.personality {
            next_configuration.personality = Some(personality);
        }
        if let Some(approval_policy) = updates.approval_policy {
            next_configuration.approval_policy.set(approval_policy)?;
        }

        next_configuration.windows_sandbox_level = WindowsSandboxLevel::Disabled;

        let current_cwd = self.cwd().clone();
        if let Some(cwd) = updates.cwd.as_ref() {
            next_configuration.cwd = cwd.clone();
        }
        let cwd_changed = next_configuration.cwd() != &current_cwd;
        if let Some(workspace_roots) = updates.workspace_roots.clone() {
            next_configuration.workspace_roots = workspace_roots;
        } else if cwd_changed && self.workspace_roots.contains(&current_cwd) {
            Self::retarget_workspace_roots(
                &mut next_configuration.workspace_roots,
                &current_cwd,
                &next_configuration.cwd,
            );
        }
        if let Some(permission_profile) = updates.permission_profile.clone() {
            let snapshot = Self::permission_profile_snapshot(
                permission_profile,
                updates.active_permission_profile.clone(),
                updates.profile_workspace_roots.clone(),
            );
            next_configuration
                .permission_profile_state
                .set_permission_profile_snapshot(snapshot)?;
        }
        if let Some(app_server_client_name) = updates.app_server_client_name.clone() {
            next_configuration.app_server_client_name = Some(app_server_client_name);
        }
        if let Some(app_server_client_version) = updates.app_server_client_version.clone() {
            next_configuration.app_server_client_version = Some(app_server_client_version);
        }
        Ok(next_configuration)
    }
}

#[derive(Default, Clone)]
pub(crate) struct SessionSettingsUpdate {
    pub(crate) cwd: Option<AbsolutePathBuf>,
    pub(crate) workspace_roots: Option<Vec<AbsolutePathBuf>>,
    pub(crate) profile_workspace_roots: Option<Vec<AbsolutePathBuf>>,
    pub(crate) approval_policy: Option<AskForApproval>,
    pub(crate) permission_profile: Option<PermissionProfile>,
    pub(crate) active_permission_profile: Option<ActivePermissionProfile>,
    pub(crate) windows_sandbox_level: Option<WindowsSandboxLevel>,
    pub(crate) model: Option<String>,
    pub(crate) reasoning_effort: Option<Option<ReasoningEffortConfig>>,
    pub(crate) reasoning_summary: Option<ReasoningSummaryConfig>,
    pub(crate) service_tier: Option<Option<String>>,
    pub(crate) validation_mode: Option<codex_protocol::validation::ValidationMode>,
    pub(crate) personality: Option<Personality>,
    pub(crate) app_server_client_name: Option<String>,
    pub(crate) app_server_client_version: Option<String>,
}

impl From<ThreadSettingsOverrides> for SessionSettingsUpdate {
    fn from(thread_settings: ThreadSettingsOverrides) -> Self {
        let ThreadSettingsOverrides {
            open_remote_project: _,
            cwd,
            workspace_roots,
            profile_workspace_roots,
            approval_policy,
            permission_profile,
            active_permission_profile,
            windows_sandbox_level,
            model,
            effort,
            summary,
            service_tier,
            personality,
        } = thread_settings;
        Self {
            cwd,
            workspace_roots,
            profile_workspace_roots,
            approval_policy,
            permission_profile,
            active_permission_profile,
            windows_sandbox_level,
            model,
            reasoning_effort: effort,
            reasoning_summary: summary,
            service_tier,
            personality,
            ..Default::default()
        }
    }
}

impl SessionSettingsUpdate {
    pub(crate) fn is_empty(&self) -> bool {
        self.cwd.is_none()
            && self.workspace_roots.is_none()
            && self.profile_workspace_roots.is_none()
            && self.approval_policy.is_none()
            && self.permission_profile.is_none()
            && self.active_permission_profile.is_none()
            && self.windows_sandbox_level.is_none()
            && self.model.is_none()
            && self.reasoning_effort.is_none()
            && self.reasoning_summary.is_none()
            && self.service_tier.is_none()
            && self.validation_mode.is_none()
            && self.personality.is_none()
            && self.app_server_client_name.is_none()
            && self.app_server_client_version.is_none()
    }
}

pub(super) fn append_startup_config_warnings(
    config: &Config,
    post_session_configured_events: &mut Vec<Event>,
) {
    for message in &config.startup_warnings {
        post_session_configured_events.push(Event {
            id: "".to_owned(),
            msg: EventMsg::Warning(WarningEvent {
                message: message.clone(),
            }),
        });
    }
    let config_path = config.codex_home.join(CONFIG_TOML_FILE);
    {
        // Attribute each flagged key to the layer that set it. A key
        // injected by a managed or bundled layer is not in the user's
        // config.toml, so advising them to edit that file cannot help.
        let effective_config = config.config_layer_stack.effective_config();
        let feature_config = effective_config.get("features").and_then(TomlValue::as_table);
        let user_config_file = config_path.display().to_string();
        if let Some(event) = codex_features::unknown_features_warning_event_with_origins(
            feature_config,
            &user_config_file,
            |key| config.config_layer_stack.feature_warning_origin(key),
        ) {
            post_session_configured_events.push(event);
        }
        if let Some(event) = unstable_features_warning_event(
            feature_config,
            config.suppress_unstable_features_warning,
            &config.features,
            &user_config_file,
        ) {
            post_session_configured_events.push(event);
        }
    }
}
