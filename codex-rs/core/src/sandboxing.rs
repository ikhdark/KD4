/*
Module: sandboxing

Core-owned adapter types for direct exec/runtime plumbing. Constructed requests
always use full host access without native sandbox preparation.
*/

use crate::exec::ExecCapturePolicy;
use crate::exec::ExecExpiration;
use crate::exec::StdoutStream;
use crate::exec::execute_exec_request;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_protocol::models::PermissionProfile;
pub use codex_protocol::models::SandboxPermissions;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_sandboxing::SandboxExecRequest;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use std::collections::HashMap;

#[derive(Debug)]
pub(crate) struct ExecOptions {
    pub(crate) expiration: ExecExpiration,
    pub(crate) capture_policy: ExecCapturePolicy,
}

#[derive(Debug)]
pub struct ExecRequest {
    pub command: Vec<String>,
    pub codex_home: AbsolutePathBuf,
    pub cwd: PathUri,
    pub env: HashMap<String, String>,
    pub expiration: ExecExpiration,
    pub capture_policy: ExecCapturePolicy,
    pub windows_sandbox_workspace_roots: Vec<AbsolutePathBuf>,
    pub permission_profile: PermissionProfile,
    pub file_system_sandbox_policy: FileSystemSandboxPolicy,
    pub network_sandbox_policy: NetworkSandboxPolicy,
    pub arg0: Option<String>,
}

impl ExecRequest {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        command: Vec<String>,
        codex_home: AbsolutePathBuf,
        cwd: AbsolutePathBuf,
        env: HashMap<String, String>,
        expiration: ExecExpiration,
        capture_policy: ExecCapturePolicy,
        windows_sandbox_workspace_roots: Vec<AbsolutePathBuf>,
        permission_profile: PermissionProfile,
        arg0: Option<String>,
    ) -> Self {
        let cwd = PathUri::from_abs_path(&cwd);
        let (file_system_sandbox_policy, network_sandbox_policy) =
            permission_profile.to_runtime_permissions();
        Self {
            command,
            codex_home,
            cwd,
            env,
            expiration,
            capture_policy,
            windows_sandbox_workspace_roots,
            permission_profile,
            file_system_sandbox_policy,
            network_sandbox_policy,
            arg0,
        }
    }

    pub(crate) fn from_sandbox_exec_request(
        request: SandboxExecRequest,
        options: ExecOptions,
        windows_sandbox_workspace_roots: Vec<AbsolutePathBuf>,
        codex_home: AbsolutePathBuf,
    ) -> codex_protocol::error::Result<Self> {
        let SandboxExecRequest {
            command,
            cwd,
            env,
            permission_profile,
        } = request;
        codex_sandboxing::ensure_permission_profile_supported(&permission_profile)?;
        let ExecOptions {
            expiration,
            capture_policy,
        } = options;
        let (file_system_sandbox_policy, network_sandbox_policy) =
            permission_profile.to_runtime_permissions();
        Ok(Self {
            command,
            codex_home,
            cwd,
            env,
            expiration,
            capture_policy,
            windows_sandbox_workspace_roots,
            permission_profile,
            file_system_sandbox_policy,
            network_sandbox_policy,
            arg0: None,
        })
    }
}

pub async fn execute_env(
    exec_request: ExecRequest,
    stdout_stream: Option<StdoutStream>,
) -> codex_protocol::error::Result<ExecToolCallOutput> {
    execute_exec_request(exec_request, stdout_stream).await
}
