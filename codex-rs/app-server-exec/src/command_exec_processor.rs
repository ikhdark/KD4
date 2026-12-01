use std::collections::HashMap;
use std::sync::Arc;

use codex_app_server_config::config_manager::ConfigManager;
use codex_app_server_protocol_types::ClientResponsePayload;
use codex_app_server_protocol_types::CommandExecParams;
use codex_app_server_protocol_types::CommandExecResizeParams;
use codex_app_server_protocol_types::CommandExecTerminateParams;
use codex_app_server_protocol_types::CommandExecWriteParams;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_rpc::connection_rpc_gate::ConnectionRpcGate;
use codex_app_server_rpc::error_code::internal_error;
use codex_app_server_rpc::error_code::invalid_params;
use codex_app_server_rpc::error_code::invalid_request;
use codex_app_server_rpc::outgoing_message::ConnectionId;
use codex_app_server_rpc::outgoing_message::ConnectionRequestId;
use codex_app_server_rpc::outgoing_message::OutgoingMessageSender;
use codex_core::config::Config;
use codex_core::config::ConfigOverrides;
use codex_core::exec::ExecCapturePolicy;
use codex_core::exec::ExecExpiration;
use codex_core::exec::ExecParams;
use codex_core::exec_env::create_env;
use codex_core::sandboxing::SandboxPermissions;
use codex_core::windows_sandbox::WindowsSandboxLevelExt;
use codex_exec_server::EnvironmentManager;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_pty::DEFAULT_OUTPUT_BYTES_CAP;
use tokio_util::sync::CancellationToken;

use crate::command_exec::CommandExecManager;
use crate::command_exec::StartCommandExecParams;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CommandExecLogMetadata {
    argv_count: usize,
    env_key_count: usize,
    process_id_present: bool,
    tty: bool,
    stream_stdin: bool,
    stream_stdout_stderr: bool,
    output_cap_present: bool,
    disable_output_cap: bool,
    disable_timeout: bool,
    timeout_present: bool,
    cwd_present: bool,
    size_present: bool,
    sandbox_policy_present: bool,
    permission_profile_present: bool,
}

fn command_exec_log_metadata(params: &CommandExecParams) -> CommandExecLogMetadata {
    CommandExecLogMetadata {
        argv_count: params.command.len(),
        env_key_count: params.env.as_ref().map_or(0, HashMap::len),
        process_id_present: params.process_id.is_some(),
        tty: params.tty,
        stream_stdin: params.stream_stdin,
        stream_stdout_stderr: params.stream_stdout_stderr,
        output_cap_present: params.output_bytes_cap.is_some(),
        disable_output_cap: params.disable_output_cap,
        disable_timeout: params.disable_timeout,
        timeout_present: params.timeout_ms.is_some(),
        cwd_present: params.cwd.is_some(),
        size_present: params.size.is_some(),
        sandbox_policy_present: params.sandbox_policy.is_some(),
        permission_profile_present: params.permission_profile.is_some(),
    }
}

fn log_command_exec_request(params: &CommandExecParams) {
    let metadata = command_exec_log_metadata(params);
    tracing::debug!(
        rpc.method = "command/exec",
        argv_count = metadata.argv_count,
        env_key_count = metadata.env_key_count,
        process_id_present = metadata.process_id_present,
        tty = metadata.tty,
        stream_stdin = metadata.stream_stdin,
        stream_stdout_stderr = metadata.stream_stdout_stderr,
        output_cap_present = metadata.output_cap_present,
        disable_output_cap = metadata.disable_output_cap,
        disable_timeout = metadata.disable_timeout,
        timeout_present = metadata.timeout_present,
        cwd_present = metadata.cwd_present,
        size_present = metadata.size_present,
        sandbox_policy_present = metadata.sandbox_policy_present,
        permission_profile_present = metadata.permission_profile_present,
        "command request"
    );
}

async fn legacy_command_exec_config(
    mut config: Config,
    cwd: &AbsolutePathBuf,
    sandbox_policy: codex_protocol::protocol::SandboxPolicy,
) -> Result<Config, JSONRPCErrorError> {
    config.cwd = cwd.clone();
    let workspace_write = matches!(
        sandbox_policy,
        codex_protocol::protocol::SandboxPolicy::WorkspaceWrite { .. }
    );
    let apply_policy = move || {
        config.set_legacy_sandbox_policy(sandbox_policy)?;
        Ok(config)
    };

    // Workspace-write conversion probes protected metadata and can read a worktree's .git file.
    // Await the conversion before handing the command to the execution manager.
    let result: codex_core::config::ConstraintResult<Config> = if workspace_write {
        let span = tracing::Span::current();
        let conversion = tokio::task::spawn_blocking(move || {
            span.in_scope(|| {
                tracing::trace_span!("legacy_workspace_write_policy_conversion")
                    .in_scope(apply_policy)
            })
        });
        // If the request is dropped, abort queued work; a running probe only owns the snapshot.
        tokio_util::task::AbortOnDropHandle::new(conversion)
            .await
            .map_err(|err| {
                internal_error(format!("sandbox policy conversion worker failed: {err}"))
            })?
    } else {
        apply_policy()
    };
    result.map_err(|err| invalid_request(format!("invalid sandbox policy: {err}")))
}

/// Loads the config a `permissionProfile` request runs under.
async fn permission_profile_command_exec_config(
    config_manager: &ConfigManager,
    base_cwd: &AbsolutePathBuf,
    cwd: &AbsolutePathBuf,
    permission_profile: String,
) -> Result<Config, JSONRPCErrorError> {
    let overrides = ConfigOverrides {
        cwd: Some(cwd.to_path_buf()),
        default_permissions: Some(permission_profile),
        ..Default::default()
    };
    let config = config_manager
        .load_for_cwd(
            /*request_overrides*/ None,
            overrides,
            Some(base_cwd.to_path_buf()),
        )
        .await
        .map_err(|err| invalid_request(format!("invalid permission profile: {err}")))?;
    if let Some(warning) = config
        .startup_warnings
        .iter()
        .find(|warning| warning.contains("Configured value for `permission_profile` is disallowed"))
    {
        return Err(invalid_request(format!(
            "invalid permission profile: {warning}"
        )));
    }
    Ok(config)
}

#[derive(Clone)]
pub struct CommandExecRequestProcessor {
    fallback_cwd: AbsolutePathBuf,
    outgoing: Arc<OutgoingMessageSender>,
    config_manager: ConfigManager,
    environment_manager: Arc<EnvironmentManager>,
    command_exec_manager: CommandExecManager,
}

impl CommandExecRequestProcessor {
    pub fn new(
        config: Arc<Config>,
        outgoing: Arc<OutgoingMessageSender>,
        config_manager: ConfigManager,
        environment_manager: Arc<EnvironmentManager>,
    ) -> Self {
        Self {
            fallback_cwd: config.cwd.clone(),
            outgoing,
            config_manager,
            environment_manager,
            command_exec_manager: CommandExecManager::default(),
        }
    }

    pub async fn one_off_command_exec(
        &self,
        request_id: &ConnectionRequestId,
        params: CommandExecParams,
        rpc_gate: &ConnectionRpcGate,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.require_local_environment()?;
        self.exec_one_off_command_inner(request_id.clone(), params, rpc_gate)
            .await
            .map(|()| None)
    }

    pub async fn command_exec_write(
        &self,
        request_id: ConnectionRequestId,
        params: CommandExecWriteParams,
        rpc_gate: &ConnectionRpcGate,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.command_exec_manager
            .write_with_gate(Arc::clone(&self.outgoing), request_id, params, rpc_gate)
            .await
            .map(|()| None)
    }

    pub async fn command_exec_resize(
        &self,
        request_id: ConnectionRequestId,
        params: CommandExecResizeParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.command_exec_manager
            .resize(request_id, params)
            .await
            .map(|response| Some(response.into()))
    }

    pub async fn command_exec_terminate(
        &self,
        request_id: ConnectionRequestId,
        params: CommandExecTerminateParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.command_exec_manager
            .terminate(request_id, params)
            .await
            .map(|response| Some(response.into()))
    }

    pub async fn connection_closed(&self, connection_id: ConnectionId) {
        self.command_exec_manager
            .connection_closed(connection_id)
            .await;
    }

    pub async fn drain_run_tasks(&self) {
        self.command_exec_manager.drain_run_tasks().await;
    }

    fn require_local_environment(&self) -> Result<(), JSONRPCErrorError> {
        self.environment_manager
            .try_local_environment()
            .is_some()
            .then_some(())
            .ok_or_else(|| internal_error("local environment is not configured"))
    }

    async fn exec_one_off_command_inner(
        &self,
        request_id: ConnectionRequestId,
        params: CommandExecParams,
        rpc_gate: &ConnectionRpcGate,
    ) -> Result<(), JSONRPCErrorError> {
        log_command_exec_request(&params);

        let request = request_id.clone();

        crate::command_exec::validate_command_argv(&params.command)?;

        let CommandExecParams {
            command,
            process_id,
            tty,
            stream_stdin,
            stream_stdout_stderr,
            output_bytes_cap,
            disable_output_cap,
            disable_timeout,
            timeout_ms,
            cwd,
            env: env_overrides,
            size,
            sandbox_policy,
            permission_profile,
        } = params;
        if sandbox_policy.is_some() && permission_profile.is_some() {
            return Err(invalid_request(
                "`permissionProfile` cannot be combined with `sandboxPolicy`",
            ));
        }

        if size.is_some() && !tty {
            return Err(invalid_params("command/exec size requires tty: true"));
        }
        let size = size
            .map(|size| {
                crate::command_exec::terminal_size_from_protocol(size.into_inner(), "command/exec")
            })
            .transpose()?;

        if disable_output_cap && output_bytes_cap.is_some() {
            return Err(invalid_params(
                "command/exec cannot set both outputBytesCap and disableOutputCap",
            ));
        }

        if disable_timeout && timeout_ms.is_some() {
            return Err(invalid_params(
                "command/exec cannot set both timeoutMs and disableTimeout",
            ));
        }

        if process_id.is_none() && (tty || stream_stdin || stream_stdout_stderr) {
            return Err(invalid_request("command/exec tty or streaming requires a client-supplied processId"));
        }
        if disable_timeout && process_id.is_none() {
            return Err(invalid_request(
                "command/exec disableTimeout requires a client-supplied processId",
            ));
        }
        let timeout_ms = timeout_ms.map(|timeout| u64::try_from(timeout)
            .map_err(|_| invalid_params(format!("command/exec timeoutMs must be non-negative, got {timeout}")))).transpose()?;
        let cwd = cwd.map_or_else(|| self.fallback_cwd.clone(), |cwd| self.fallback_cwd.join(cwd));
        // Resolve every execution setting from one effective snapshot. In particular,
        // sandbox setup and persisted permission changes must not leave one-off
        // commands using the server's startup environment or Windows backend.
        let config = if let Some(permission_profile) = permission_profile {
            permission_profile_command_exec_config(
                &self.config_manager,
                &self.fallback_cwd,
                &cwd,
                permission_profile,
            )
            .await?
        } else {
            let config = self
                .config_manager
                .load_for_cwd(
                    None,
                    ConfigOverrides {
                        cwd: Some(cwd.to_path_buf()),
                        ..Default::default()
                    },
                    Some(self.fallback_cwd.to_path_buf()),
                )
                .await
                .map_err(|err| {
                    internal_error(format!("failed to load command configuration: {err}"))
                })?;
            if let Some(policy) = sandbox_policy.map(|policy| policy.to_core()) {
                legacy_command_exec_config(config, &cwd, policy).await?
            } else {
                config
            }
        };
        let mut env = create_env(
            &config.permissions.shell_environment_policy,
            /*thread_id*/ None,
        );
        if let Some(env_overrides) = env_overrides {
            #[cfg(windows)]
            super::process_exec_processor::validate_environment_override_keys(
                &env_overrides,
                "command/exec",
            )?;
            for (key, value) in env_overrides {
                #[cfg(windows)]
                env.retain(|inherited_key, _| !super::process_exec_processor::environment_keys_equal(inherited_key, &key));
                match value {
                    Some(value) => {
                        env.insert(key, value);
                    }
                    None => {
                        env.remove(&key);
                    }
                }
            }
        }
        let windows_sandbox_level = WindowsSandboxLevel::from_config(&config);
        let output_bytes_cap = if disable_output_cap {
            None
        } else {
            Some(output_bytes_cap.unwrap_or(DEFAULT_OUTPUT_BYTES_CAP))
        };
        let expiration = if disable_timeout {
            ExecExpiration::Cancellation(CancellationToken::new())
        } else {
            match timeout_ms {
                Some(timeout_ms) => timeout_ms.into(),
                None => ExecExpiration::DefaultTimeout,
            }
        };
        let capture_policy = if disable_output_cap {
            ExecCapturePolicy::FullBuffer
        } else {
            ExecCapturePolicy::ShellTool
        };
        let sandbox_cwd = config.cwd.clone();
        let effective_permission_profile = config.permissions.effective_permission_profile();
        let windows_sandbox_workspace_roots = config.effective_workspace_roots();
        tracing::debug!(target: "codex_app_server::desktop_benchmark",
            kdr_desktop_event = "command_config",
            windows_sandbox_level = ?windows_sandbox_level,
            private_desktop = config.permissions.windows_sandbox_private_desktop,
            permissions_disabled = matches!(&effective_permission_profile,
                codex_protocol::models::PermissionProfile::Disabled),
            environment_keys = env.len(),
            workspace_roots = windows_sandbox_workspace_roots.len());
        let exec_params = ExecParams {
            command,
            codex_home: config.codex_home.clone(),
            cwd: cwd.clone(),
            expiration,
            capture_policy,
            env,
            sandbox_permissions: SandboxPermissions::UseDefault,
            windows_sandbox_level,
            windows_sandbox_private_desktop: config.permissions.windows_sandbox_private_desktop,
            justification: None,
            arg0: None,
        };

        let outgoing = self.outgoing.clone();
        let request_for_task = request.clone();

        let exec_request = codex_core::exec::build_exec_request_async(
            exec_params,
            &effective_permission_profile,
            &sandbox_cwd,
            windows_sandbox_workspace_roots.as_slice(),
        )
        .await
        .map_err(|err| internal_error(format!("exec failed: {err}")))?;
        self.command_exec_manager
            .start_with_gate(
                StartCommandExecParams {
                    outgoing,
                    request_id: request_for_task,
                    process_id,
                    exec_request,
                    tty,
                    stream_stdin,
                    stream_stdout_stderr,
                    output_bytes_cap,
                    size,
                },
                rpc_gate,
            )
            .await
    }
}

