use super::ThreadSettingsBuildParams;
use super::TurnRequestProcessor;
use codex_protocol::protocol::Submission;
use crate::request_processors::AbsolutePathBuf;
use crate::request_processors::CodexThread;
use crate::request_processors::CodexThreadSettingsOverrides;
use crate::request_processors::ConfigOverrides;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Op;
use crate::request_processors::Result;
use crate::request_processors::ThreadSettingsUpdateParams;
use crate::request_processors::ThreadSettingsUpdateResponse;
use crate::request_processors::config_errors::ConfigLoadResultExt;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::resolve_request_cwd;
use crate::request_processors::resolve_runtime_workspace_roots;
use crate::request_processors::thread_access::load_thread;
use crate::request_processors::thread_access::submit_core_op;

// The phone groups recent threads by cwd. Resolve a new chat's folder before
// settings validation, never by running a shell or sending the command to a model.
pub(super) async fn remote_project_folder(argument: &str) -> Result<AbsolutePathBuf, JSONRPCErrorError> {
    let argument = argument.trim();
    let argument = argument
        .strip_prefix('"')
        .and_then(|path| path.strip_suffix('"'))
        .unwrap_or(argument);
    let path = std::path::Path::new(argument);
    let invalid = || invalid_request(
        "Use /project followed by a Desktop folder name or an absolute Windows folder, e.g. /project C:/Work/My App",
    );
    let mut components = path.components();
    let folder = match components.next() {
        Some(std::path::Component::Prefix(prefix))
            if matches!(prefix.kind(), std::path::Prefix::Disk(_)) && path.is_absolute() =>
        {
            path.to_path_buf()
        }
        Some(std::path::Component::Normal(name)) if components.next().is_none() => {
            std::path::PathBuf::from(std::env::var_os("USERPROFILE").ok_or_else(invalid)?)
                .join("Desktop")
                .join(name)
        }
        _ => return Err(invalid()),
    };
    let folder = AbsolutePathBuf::from_absolute_path_checked(folder).map_err(|_| invalid())?;
    if !tokio::fs::metadata(folder.as_path()).await.is_ok_and(|metadata| metadata.is_dir()) {
        return Err(invalid_request(format!(
            "Cannot open folder {}. Check the path and folder permissions on the PC.",
            folder.display()
        )));
    }
    Ok(folder)
}

impl TurnRequestProcessor {
    pub(super) async fn build_thread_settings_overrides(
        &self,
        thread: &CodexThread,
        params: ThreadSettingsBuildParams,
    ) -> Result<codex_protocol::protocol::ThreadSettingsOverrides, JSONRPCErrorError> {
        let ThreadSettingsBuildParams {
            cwd,
            runtime_workspace_roots,
            approval_policy,
            permissions,
            model,
            service_tier,
            effort,
            summary,
            personality,
        } = params;

        let runtime_workspace_roots_request = runtime_workspace_roots;
        // `thread/settings/update` only acknowledges that the update was queued.
        // Clients that send dependent partial updates should wait for
        // `thread/settings/updated` or combine the fields in one request.
        let has_any_overrides = cwd.is_some()
            || runtime_workspace_roots_request.is_some()
            || approval_policy.is_some()
            || permissions.is_some()
            || model.is_some()
            || service_tier.is_some()
            || effort.is_some()
            || summary.is_some()
            || personality.is_some();

        let runtime_workspace_roots =
            runtime_workspace_roots_request.map(resolve_runtime_workspace_roots);
        let approval_policy =
            approval_policy.map(codex_app_server_protocol_types::AskForApproval::to_core);
        let (permission_profile, active_permission_profile, profile_workspace_roots) =
            if let Some(permissions) = permissions {
                let snapshot = thread.config_snapshot().await;
                let overrides = ConfigOverrides {
                    cwd: cwd.as_ref().map(AbsolutePathBuf::to_path_buf),
                    workspace_roots: Some(
                        runtime_workspace_roots
                            .clone()
                            .unwrap_or_else(|| snapshot.workspace_roots.clone()),
                    ),
                    default_permissions: Some(permissions),
                    ..Default::default()
                };
                let config = self
                    .config_manager
                    .load_for_cwd(
                        /*request_overrides*/ None,
                        overrides,
                        Some(snapshot.cwd().to_path_buf()),
                    )
                    .await
                    .map_config_load_error()?;
                (
                    Some(config.permissions.permission_profile().clone()),
                    config.permissions.active_permission_profile(),
                    Some(config.permissions.profile_workspace_roots().to_vec()),
                )
            } else {
                (None, None, None)
            };
        let effort = effort.map(Some);

        if has_any_overrides {
            thread
                .preview_thread_settings_overrides(CodexThreadSettingsOverrides {
                    cwd: cwd.clone(),
                    workspace_roots: runtime_workspace_roots.clone(),
                    approval_policy,
                    permission_profile: permission_profile.clone(),
                    active_permission_profile: active_permission_profile.clone(),
                    profile_workspace_roots: profile_workspace_roots.clone(),
                    windows_sandbox_level: None,
                    model: model.clone(),
                    effort: effort.clone(),
                    summary,
                    service_tier: service_tier.clone(),
                    personality,
                })
                .await
                .map_err(|err| {
                    invalid_request(format!("invalid thread settings override: {err}"))
                })?;
        }

        Ok(codex_protocol::protocol::ThreadSettingsOverrides {
            open_remote_project: false,
            cwd,
            workspace_roots: runtime_workspace_roots,
            profile_workspace_roots,
            approval_policy,
            permission_profile,
            active_permission_profile,
            windows_sandbox_level: None,
            model,
            effort,
            summary,
            service_tier,
            personality,
        })
    }

    pub(crate) async fn thread_settings_update(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadSettingsUpdateParams,
    ) -> Result<ThreadSettingsUpdateResponse, JSONRPCErrorError> {
        let (thread_id, thread) = load_thread(&self.thread_manager, &params.thread_id).await?;
        let cwd = resolve_request_cwd(params.cwd)?;
        let thread_settings = self
            .build_thread_settings_overrides(
                thread.as_ref(),
                ThreadSettingsBuildParams {
                    cwd,
                    runtime_workspace_roots: None,
                    approval_policy: params.approval_policy,
                    permissions: params.permissions,
                    model: params.model,
                    service_tier: params.service_tier,
                    effort: params.effort,
                    summary: params.summary,
                    personality: params.personality,
                },
            )
            .await?;
        let has_settings =
            thread_settings != codex_protocol::protocol::ThreadSettingsOverrides::default();
        if let Some(update_id) = params.update_id {
            if update_id.trim().is_empty() || update_id.len() > 128 {
                return Err(invalid_request(
                    "updateId must be nonempty and at most 128 bytes",
                ));
            }
            if !has_settings {
                return Err(invalid_request("a correlated update must specify settings"));
            }
            let (_, experimental_subscribers) =
                self.thread_state_manager.connection_ids_for_thread(thread_id).await;
            if !experimental_subscribers.contains(&request_id.connection_id) {
                return Err(invalid_request(
                    "correlated thread settings updates require a thread subscription",
                ));
            }
            let state = self
                .thread_state_manager
                .existing_thread_state(thread_id)
                .await
                .ok_or_else(|| invalid_request("thread settings listener is unavailable"))?;
            let trace = self.outgoing.request_trace_context(request_id).await;
            let submission_id = thread.reserve_turn_id();
            {
                let mut state = state.lock().await;
                if !state.listener_matches(&thread) {
                    return Err(invalid_request("thread settings listener is unavailable"));
                }
                state
                    .reserve_thread_settings_update(
                        submission_id.clone(),
                        request_id.connection_id,
                        update_id,
                    )
                    .map_err(invalid_request)?;
            }
            // Core can send the application event before the enqueue response.
            let result = thread
                .submit_with_id(Submission {
                    id: submission_id.clone(),
                    op: Op::ThreadSettings { thread_settings },
                    client_user_message_id: None,
                    trace,
                })
                .await;
            if let Err(err) = result {
                state
                    .lock()
                    .await
                    .take_thread_settings_update(&submission_id);
                return Err(internal_error(format!(
                    "failed to update thread settings: {err}"
                )));
            }
        } else if has_settings {
            submit_core_op(
                &self.outgoing,
                request_id,
                thread.as_ref(),
                Op::ThreadSettings { thread_settings },
            )
            .await
            .map_err(|err| internal_error(format!("failed to update thread settings: {err}")))?;
        }

        Ok(ThreadSettingsUpdateResponse {})
    }
}
