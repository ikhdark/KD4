//! Owns the approval identity of a unified exec command.

use std::collections::BTreeSet;

use codex_protocol::protocol::ReviewDecision;
use codex_protocol::request_permissions::UriAdditionalPermissionProfile;
use codex_utils_path_uri::PathUri;
use futures::future::BoxFuture;

use crate::command_canonicalization::approval_command_for_cache;
use codex_protocol::models::SandboxPermissions;
use crate::tools::sandboxing::Approvable;
use crate::tools::sandboxing::ApprovalCtx;
use crate::tools::sandboxing::ApprovalResolution;
use crate::tools::sandboxing::ExecApprovalRequirement;
use crate::tools::sandboxing::PermissionRequestPayload;
use crate::tools::sandboxing::with_cached_approval;
use super::UnifiedExecRequest;
use super::UnifiedExecRuntime;

fn unified_exec_approval_reason(
    reason: Option<String>,
    permissions: Option<&UriAdditionalPermissionProfile>,
) -> Option<String> {
    let Some(permissions) = permissions else {
        return reason;
    };
    #[expect(
        clippy::expect_used,
        reason = "URI permission profiles contain only JSON-serializable scalars, paths serialized as strings, and sequences; never silently omit approval grants"
    )]
    let profile =
        serde_json::to_string(permissions).expect("URI permission profiles are JSON serializable");
    Some(format!(
        "{}Additional permissions (canonical URI profile): {profile}",
        reason
            .map(|reason| format!("{reason}\n"))
            .unwrap_or_default()
    ))
}

/// Cache key for approval decisions that can be reused across equivalent
/// unified-exec launches.
#[derive(serde::Serialize, Clone, Debug, Eq, PartialEq, Hash)]
pub struct UnifiedExecApprovalKey {
    pub environment_id: String,
    pub approval_scope_id: String,
    pub command: crate::command_canonicalization::ApprovalCommand,
    pub environment_overrides: std::collections::BTreeMap<String, String>,
    // A command can restore an otherwise filtered policy entry with the same
    // name and value. The merged requested map alone cannot identify that grant.
    pub command_env_names: BTreeSet<String>,
    pub cwd: PathUri,
    pub tty: bool,
    pub pipe_stdin: bool,
    pub sandbox_permissions: SandboxPermissions,
    pub additional_permissions: Option<UriAdditionalPermissionProfile>,
}

impl Approvable<UnifiedExecRequest> for UnifiedExecRuntime<'_> {
    type ApprovalKey = UnifiedExecApprovalKey;

    fn approval_keys(&self, req: &UnifiedExecRequest) -> Vec<Self::ApprovalKey> {
        vec![UnifiedExecApprovalKey {
            environment_id: req.turn_environment.environment_id.clone(),
            approval_scope_id: req
                .turn_environment
                .environment
                .approval_scope_id()
                .to_string(),
            command: approval_command_for_cache(&req.command_for_approval),
            environment_overrides: req.explicit_env_overrides.clone().into_iter().collect(),
            command_env_names: req.command_env_names.clone(),
            cwd: req.cwd.clone(),
            tty: req.tty,
            pipe_stdin: req.pipe_stdin,
            sandbox_permissions: req.sandbox_permissions,
            additional_permissions: req.canonical_additional_permissions(),
        }]
    }

    fn start_approval_async<'b>(
        &'b mut self,
        req: &'b UnifiedExecRequest,
        ctx: ApprovalCtx<'b>,
    ) -> BoxFuture<'b, ApprovalResolution> {
        let keys = self.approval_keys(req);
        let session = ctx.session;
        let turn = ctx.turn;
        let call_id = ctx.call_id.to_string();
        let command = req.command_for_approval.clone();
        let environment_id = Some(req.turn_environment.environment_id.clone());
        let reason = ctx
            .retry_reason
            .clone()
            .or_else(|| req.justification.clone());
        let permissions = req.canonical_additional_permissions();
        // Legacy structured approvals are host-native. The existing reason is
        // preserved by all clients and must show every URI grant, including foreign paths.
        let reason = unified_exec_approval_reason(reason, permissions.as_ref());
        let reason = if req.command_env_names.is_empty() {
            reason
        } else {
            Some(format!(
                "{}Command-scoped environment overrides: {}",
                reason
                    .map(|reason| format!("{reason}\n"))
                    .unwrap_or_default(),
                serde_json::json!(&req.command_env_names)
            ))
        };
        Box::pin(async move {
            with_cached_approval(&session.services, "unified_exec", keys, || async move {
                let available_decisions = permissions
                    .as_ref()
                    .map(|_| vec![ReviewDecision::Approved, ReviewDecision::Abort]);
                session
                    .request_command_approval(
                        turn,
                        call_id,
                        /*approval_id*/ None,
                        environment_id,
                        command,
                        req.cwd.clone(),
                        reason,
                        ctx.network_approval_context.clone(),
                        req.exec_approval_requirement
                            .proposed_execpolicy_amendment()
                            .cloned(),
                        req.additional_permissions.clone(),
                        available_decisions,
                    )
                    .await
            })
            .await
        })
    }

    fn exec_approval_requirement(
        &self,
        req: &UnifiedExecRequest,
    ) -> Option<ExecApprovalRequirement> {
        Some(req.exec_approval_requirement.clone())
    }

    fn permission_request_payload(
        &self,
        req: &UnifiedExecRequest,
    ) -> Option<PermissionRequestPayload> {
        let mut payload = PermissionRequestPayload::bash(
            req.hook_command.clone(),
            req.justification.clone(),
        );
        if !req.command_env_names.is_empty() {
            payload.tool_input["command_env_names"] = serde_json::json!(&req.command_env_names);
        }
        Some(payload)
    }

    fn permission_request_cwd(&self, req: &UnifiedExecRequest) -> Option<PathUri> {
        Some(req.cwd.clone())
    }
}
