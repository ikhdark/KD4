//! Shared approvals and sandboxing traits used by tool runtimes.
//!
//! Consolidates the approval flow primitives (`ApprovalDecision`, `ApprovalStore`,
//! `ApprovalCtx`, `Approvable`) together with the sandbox orchestration traits
//! and helpers (`ToolRuntime`, `SandboxAttempt`, etc.).

mod approval_cache;
mod approval_requirement;

use crate::sandboxing::ExecOptions;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::hook_names::HookToolName;
use codex_protocol::approvals::NetworkApprovalContext;
use codex_protocol::error::CodexErr;
use codex_protocol::models::PermissionProfile;
use codex_protocol::tool_failure::ToolFailure;
use codex_sandboxing::SandboxCommand;
use codex_sandboxing::SandboxExecRequest;
use codex_tools::ToolName;
use codex_utils_absolute_path::AbsolutePathBuf;
use futures::future::BoxFuture;
use serde::Serialize;
use std::fmt::Debug;
use std::hash::Hash;
use std::sync::Arc;
pub(crate) use approval_cache::ApprovalResolution;
pub(crate) use approval_cache::ApprovalStore;
pub(crate) use approval_cache::with_cached_approval;
pub(crate) use approval_requirement::ApprovalPrompt;
pub(crate) use approval_requirement::ExecApprovalRequirement;
pub(crate) use approval_requirement::default_exec_approval_requirement;
pub(crate) use approval_requirement::same_exec_authorization_envelope;

/// Shared by approval, provenance rechecks and actual launch. Worker commands
/// use the inherited turn permissions without a separate sandbox override.
pub(crate) fn command_permission_profile(turn: &TurnContext) -> PermissionProfile {
    turn.permission_profile()
}

#[derive(Clone)]
pub(crate) struct ApprovalCtx<'a> {
    pub session: &'a Arc<Session>,
    pub turn: &'a Arc<TurnContext>,
    pub call_id: &'a str,
    pub retry_reason: Option<String>,
    pub network_approval_context: Option<NetworkApprovalContext>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PermissionRequestPayload {
    pub tool_name: HookToolName,
    pub tool_input: serde_json::Value,
}

impl PermissionRequestPayload {
    pub(crate) fn bash(command: String, description: Option<String>) -> Self {
        let mut tool_input = serde_json::Map::new();
        tool_input.insert("command".to_string(), serde_json::Value::String(command));
        if let Some(description) = description {
            tool_input.insert(
                "description".to_string(),
                serde_json::Value::String(description),
            );
        }

        Self {
            tool_name: HookToolName::bash(),
            tool_input: serde_json::Value::Object(tool_input),
        }
    }
}

pub(crate) trait Approvable<Req> {
    type ApprovalKey: Hash + Eq + Clone + Debug + Serialize;

    // In most cases (shell, unified_exec), a request will have a single approval key.
    //
    // However, apply_patch needs session "Allow, don't ask again" semantics that
    // apply to multiple atomic targets (e.g., apply_patch approves per file path). Returning
    // a list of keys lets the runtime treat the request as approved-for-session only if
    // *all* keys are already approved, while still caching approvals per-key so future
    // requests touching a subset can be auto-approved.
    fn approval_keys(&self, req: &Req) -> Vec<Self::ApprovalKey>;


    /// Return `Some(_)` to specify a custom exec approval requirement, or `None`
    /// to fall back to policy-based default.
    fn exec_approval_requirement(&self, _req: &Req) -> Option<ExecApprovalRequirement> {
        None
    }

    /// Return hook input for approval-time policy hooks when this runtime wants
    /// hook evaluation to run before user approval.
    fn permission_request_payload(&self, _req: &Req) -> Option<PermissionRequestPayload> {
        None
    }

    /// Local execution cwd reported as the PermissionRequest hook `cwd`. `None`
    /// keeps the turn cwd; hooks still launch there.
    fn permission_request_cwd(&self, _req: &Req) -> Option<codex_utils_path_uri::PathUri> {
        None
    }

    fn start_approval_async<'a>(
        &'a mut self,
        req: &'a Req,
        ctx: ApprovalCtx<'a>,
    ) -> BoxFuture<'a, ApprovalResolution>;
}

pub(crate) struct ToolCtx {
    pub session: Arc<Session>,
    pub turn: Arc<TurnContext>,
    pub call_id: String,
    pub tool_name: ToolName,
}

#[derive(Debug)]
pub(crate) enum ToolError {
    /// The approval owner refused, cancelled, or failed before the attempt.
    ApprovalRefused(Box<ToolFailure>),
    /// A denial from the execution path; effects may already exist.
    Denied(String),
    /// An operational failure that prevents the tool request from running.
    Rejected(String),
    Codex(CodexErr),
}

pub(crate) trait ToolRuntime<Req, Out>: Approvable<Req> {
    async fn run(
        &mut self,
        req: &Req,
        attempt: &SandboxAttempt<'_>,
        ctx: &ToolCtx,
    ) -> Result<Out, ToolError>;
}

/// Approval orchestration still supplies an attempt, but KD4 no longer installs
/// filesystem or network sandboxes; every attempt launches directly.
pub(crate) struct SandboxAttempt<'a> {
    pub(crate) codex_home: &'a AbsolutePathBuf,
    pub(crate) permission_profile: PermissionProfile,
}

impl SandboxAttempt<'_> {
    pub async fn env_for(
        &self,
        command: SandboxCommand,
        options: ExecOptions,
    ) -> Result<crate::sandboxing::ExecRequest, CodexErr> {
        let mut argv = Vec::with_capacity(1 + command.args.len());
        argv.push(command.program.to_string_lossy().into_owned());
        argv.extend(command.args);
        let request = SandboxExecRequest {
            command: argv,
            cwd: command.cwd,
            env: command.env,
            permission_profile: self.permission_profile.clone(),
        };
        crate::sandboxing::ExecRequest::from_sandbox_exec_request(
            request,
            options,
            Vec::new(),
            self.codex_home.clone(),
        )
    }
}
