use super::*;
use crate::config::PermissionProfileSnapshot;
use codex_config::types::WindowsSandboxModeToml;
use codex_extension_api::LoadedUserInstructions;
use codex_login::default_client::CODEX_INTERNAL_ORIGINATOR_OVERRIDE_ENV_VAR;
use codex_login::default_client::originator;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::persisted_thread_settings::reduce_persisted_thread_settings;
use codex_utils_absolute_path::AbsolutePathBuf;

#[derive(serde::Serialize, serde::Deserialize)]
struct InheritedInstructionSnapshot {
    version: u8,
    source_parent_thread_id: ThreadId,
    instructions: Option<InheritedInstructionBody>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct InheritedInstructionBody {
    source: AbsolutePathBuf,
    text: String,
    sha256: String,
}

pub(crate) fn capture_inherited_user_instructions(
    parent: ThreadId,
    instructions: Option<codex_extension_api::UserInstructions>,
) -> CodexResult<String> {
    let snapshot = InheritedInstructionSnapshot {
        version: 1,
        source_parent_thread_id: parent,
        instructions: instructions.map(|instructions| {
            let digest = <sha2::Sha256 as sha2::Digest>::digest(instructions.text.as_bytes());
            InheritedInstructionBody {
                source: instructions.source,
                text: instructions.text,
                sha256: hex::encode(digest),
            }
        }),
    };
    serde_json::to_string(&snapshot).map_err(|error| CodexErr::Fatal(format!(
        "failed to retain inherited instruction snapshot: {error}"
    )))
}

fn restore_inherited_user_instructions(
    snapshot: &str,
) -> CodexResult<Option<codex_extension_api::UserInstructions>> {
    let snapshot: InheritedInstructionSnapshot = serde_json::from_str(snapshot)
        .map_err(|error| CodexErr::InvalidRequest(format!(
            "child instruction recovery is blocked: invalid inherited snapshot ({error})"
        )))?;
    if snapshot.version != 1 {
        return Err(CodexErr::InvalidRequest(
            "child instruction recovery is blocked: unsupported inherited snapshot version".to_string(),
        ));
    }
    snapshot.instructions.map(|body| {
        let digest = <sha2::Sha256 as sha2::Digest>::digest(body.text.as_bytes());
        if body.sha256 != hex::encode(digest) {
            return Err(CodexErr::InvalidRequest(
                "child instruction recovery is blocked: inherited snapshot digest mismatch".to_string(),
            ));
        }
        Ok(codex_extension_api::UserInstructions { text: body.text, source: body.source })
    }).transpose()
}

pub(super) fn resolve_persisted_thread_settings(
    history: &InitialHistory,
    reconstruction: &mut ThreadSettingsReconstruction,
) -> PersistedThreadSettings {
    reconstruction.precomputed.take().unwrap_or_else(|| {
        reduce_persisted_thread_settings(
            history.get_rollout_items(),
            std::mem::take(&mut reconstruction.fallback),
        )
    })
}

fn originator_from_service_name(service_name: Option<&str>) -> Option<String> {
    let service_name = service_name?.trim();
    for originator in ["codex_work_desktop", "codex_work_web", "codex_work_mobile"] {
        if service_name.eq_ignore_ascii_case(originator) {
            return Some(originator.to_string());
        }
    }
    None
}

fn effective_originator_value(
    metrics_service_name: Option<&str>,
    env_originator: Option<String>,
    persisted_originator: Option<String>,
    inherited_originator: Option<String>,
    default_originator: String,
) -> String {
    originator_from_service_name(metrics_service_name)
        .or(persisted_originator)
        .or(inherited_originator)
        .or(env_originator)
        .unwrap_or(default_originator)
}

pub(super) fn invalid_reconstructed_setting(error: impl std::fmt::Display) -> CodexErr {
    CodexErr::InvalidRequest(format!(
        "persisted thread settings are no longer allowed by the active configuration: {error}"
    ))
}

pub(super) async fn apply_reconstructed_settings_to_config_async(
    mut config: Config,
    settings: &PersistedThreadSettings,
) -> CodexResult<Config> {
    let settings = settings.clone();
    // Reconstruct the saved settings before publishing the resumed thread.
    tokio::task::spawn_blocking(move || {
        apply_reconstructed_settings_to_config(&mut config, &settings)?;
        Ok(config)
    })
    .await
    .map_err(|error| {
        CodexErr::Fatal(format!("thread settings projection worker failed: {error}"))
    })?
}

fn apply_reconstructed_settings_to_config(
    config: &mut Config,
    settings: &PersistedThreadSettings,
) -> CodexResult<()> {
    if let Some(model) = settings.model.as_ref() {
        config.model = Some(model.clone());
    }
    if let Some(service_tier) = settings.service_tier.as_ref() {
        config.service_tier = service_tier.clone();
    }
    if let Some(developer_instructions) = settings.developer_instructions.as_ref() {
        config.developer_instructions = developer_instructions.clone();
    }
    if let Some(reasoning_effort) = settings.reasoning_effort.as_ref() {
        config.model_reasoning_effort = reasoning_effort.clone();
    }
    if let Some(reasoning_summary) = settings.reasoning_summary {
        config.model_reasoning_summary = reasoning_summary;
    }
    if let Some(personality) = settings.personality {
        config.personality = personality;
    }

    let previous_cwd = config.cwd.clone();
    if let Some(cwd) = settings.cwd.as_ref() {
        config.cwd = cwd.clone();
    }

    let workspace_roots = if let Some(workspace_roots) = settings.workspace_roots.as_ref() {
        Some(workspace_roots.clone())
    } else if config.cwd != previous_cwd && config.workspace_roots.contains(&previous_cwd) {
        let mut retargeted = Vec::with_capacity(config.workspace_roots.len());
        for root in &config.workspace_roots {
            let root = if root == &previous_cwd {
                config.cwd.clone()
            } else {
                root.clone()
            };
            if !retargeted.contains(&root) {
                retargeted.push(root);
            }
        }
        Some(retargeted)
    } else {
        None
    };
    if let Some(workspace_roots) = workspace_roots {
        config.workspace_roots = workspace_roots.clone();
        config.permissions.set_workspace_roots(workspace_roots);
    }

    if let Some(approval_policy) = settings.approval_policy {
        config
            .permissions
            .approval_policy
            .set(approval_policy)
            .map_err(invalid_reconstructed_setting)?;
    }

    if let Some(permission_profile) = settings.permission_profile.as_ref() {
        // Missing provenance in an older snapshot is not evidence that the
        // current process's active profile or profile roots belonged to the
        // historical thread. Apply such records as legacy permission state.
        let active_permission_profile = settings.active_permission_profile.clone().flatten();
        let profile_workspace_roots = settings.profile_workspace_roots.clone().unwrap_or_default();
        let snapshot = match active_permission_profile.as_ref() {
            Some(active_permission_profile) => {
                PermissionProfileSnapshot::active_with_profile_workspace_roots(
                    permission_profile.clone(),
                    active_permission_profile.clone(),
                    profile_workspace_roots,
                )
            }
            None => PermissionProfileSnapshot::from_session_snapshot(permission_profile.clone(), None),
        };
        config
            .permissions
            .set_permission_profile_from_session_snapshot(snapshot)
            .map_err(invalid_reconstructed_setting)?;
    }

    if let Some(windows_sandbox_level) = settings.windows_sandbox_level {
        let windows_sandbox_mode = match windows_sandbox_level {
            WindowsSandboxLevel::Disabled => None,
            WindowsSandboxLevel::RestrictedToken => Some(WindowsSandboxModeToml::Unelevated),
            WindowsSandboxLevel::Elevated => Some(WindowsSandboxModeToml::Elevated),
        };
        config
            .config_layer_stack
            .requirements()
            .windows_sandbox_mode
            .can_set(&windows_sandbox_mode)
            .map_err(invalid_reconstructed_setting)?;
    }

    Ok(())
}

pub(super) fn remove_explicit_overrides_and_retarget_roots(
    config: &Config,
    settings: &mut PersistedThreadSettings,
    mask: &PersistedThreadSettingsOverrideMask,
) {
    let explicit_cwd = config.cwd.clone();
    let persisted_cwd = settings.cwd.clone();
    settings.remove_explicit_overrides(mask);
    if mask.cwd
        && !mask.workspace_roots
        && let Some(persisted_cwd) = persisted_cwd
        && let Some(workspace_roots) = settings.workspace_roots.as_mut()
    {
        for root in workspace_roots.iter_mut() {
            if root == &persisted_cwd {
                *root = explicit_cwd.clone();
            }
        }
        let mut seen = HashSet::new();
        workspace_roots.retain(|root| seen.insert(root.clone()));
    }
}

impl ThreadManagerState {
    /// Resolves the provider snapshot for a newly spawned runtime.
    ///
    /// Loads a fresh provider snapshot for:
    /// - fresh root threads;
    /// - cold resumes;
    /// - root forks.
    ///
    /// Uses an existing snapshot for:
    /// - subagents, which inherit from their parent without invoking the
    ///   provider;
    /// - running resumes and compaction paths, which retain the live session.
    ///
    /// Provider warnings only apply to fresh loads. A child cannot silently
    /// replace an unavailable inherited snapshot with an empty instruction set.
    pub(super) async fn user_instructions_for_spawn(
        &self,
        initial_history: &InitialHistory,
        session_source: &SessionSource,
        parent_thread_id: Option<ThreadId>,
        forked_from_thread_id: Option<ThreadId>,
    ) -> CodexResult<LoadedUserInstructions> {
        let is_root_agent = !session_source.is_non_root_agent();
        if is_root_agent {
            return Ok(self
                .user_instructions_provider
                .load_user_instructions()
                .await);
        }

        if let InitialHistory::Resumed(resumed) = initial_history
            && let Some(graph) = self.agent_graph_store()
            && let Some(snapshot) = graph.thread_spawn_instruction_snapshot(resumed.conversation_id)
                .await.map_err(|error| CodexErr::InvalidRequest(format!(
                    "child instruction recovery is blocked: failed to read inherited snapshot ({error})"
                )))?
        {
            return Ok(LoadedUserInstructions {
                instructions: restore_inherited_user_instructions(&snapshot)?,
                warnings: Vec::new(),
            });
        }

        // On legacy resumes without a durable snapshot, prefer the creation
        // owner from rollout history. The current routing parent may have
        // changed since the child first inherited its instructions.
        let inherited_thread_id = initial_history
            .get_resumed_session_sources()
            .and_then(|(source, _)| source.parent_thread_id())
            .or_else(|| initial_history.get_resumed_parent_thread_id())
            .or_else(|| {
                session_source
                    .parent_thread_id()
                    .or(parent_thread_id)
                    .or(forked_from_thread_id)
            });
        let instructions = match inherited_thread_id {
            // The spawn path retains only thread IDs, so look up the live
            // runtime again here to inherit its user instructions.
            Some(thread_id) => self.get_thread(thread_id).await.map_err(|error| {
                if matches!(initial_history, InitialHistory::Resumed(_))
                    && matches!(error, CodexErr::ThreadNotFound(_))
                {
                    return CodexErr::ResumeParentNotLoaded(thread_id);
                }
                CodexErr::InvalidRequest(format!(
                    "child instruction recovery is blocked: parent {thread_id} must be loaded before resuming its child ({error})"
                ))
            })?.codex.session.user_instructions().await,
            None => return Err(CodexErr::InvalidRequest(
                "child instruction recovery is blocked: inherited instruction owner is unknown".to_string(),
            )),
        };
        Ok(LoadedUserInstructions {
            instructions,
            warnings: Vec::new(),
        })
    }

    async fn inherited_originator_for_parent_thread(
        &self,
        session_source: &SessionSource,
        parent_thread_id: Option<ThreadId>,
        forked_from_thread_id: Option<ThreadId>,
    ) -> Option<String> {
        let inherited_thread_id = match session_source {
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id, ..
            }) => Some(*parent_thread_id),
            _ => parent_thread_id.or(forked_from_thread_id),
        };
        let thread = self.get_thread(inherited_thread_id?).await.ok()?;
        let originator = thread.config_snapshot().await.originator;
        (!originator.is_empty()).then_some(originator)
    }

    pub(super) async fn effective_originator(
        &self,
        initial_history: &InitialHistory,
        metrics_service_name: Option<&str>,
        session_source: &SessionSource,
        parent_thread_id: Option<ThreadId>,
        forked_from_thread_id: Option<ThreadId>,
    ) -> String {
        let persisted_originator = initial_history.get_session_originator();
        let inherited_originator = match initial_history {
            InitialHistory::New | InitialHistory::Cleared => {
                self.inherited_originator_for_parent_thread(
                    session_source,
                    parent_thread_id,
                    forked_from_thread_id,
                )
                .await
            }
            InitialHistory::Forked(_) if persisted_originator.is_none() => {
                self.inherited_originator_for_parent_thread(
                    session_source,
                    parent_thread_id,
                    forked_from_thread_id,
                )
                .await
            }
            InitialHistory::Resumed(_) | InitialHistory::Forked(_) => None,
        };

        let env_originator = std::env::var(CODEX_INTERNAL_ORIGINATOR_OVERRIDE_ENV_VAR)
            .is_ok()
            .then(|| originator().value);
        effective_originator_value(
            metrics_service_name,
            env_originator,
            persisted_originator,
            inherited_originator,
            originator().value,
        )
    }
}
