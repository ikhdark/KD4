//! Shared approval traits used by tool runtimes.
//!
//! Consolidates the approval flow primitives (`ApprovalDecision`, `ApprovalStore`,
//! `ApprovalCtx`, `Approvable`) together with the trait of an approved launch
//! (`ToolRuntime`).

mod approval_cache;
mod approval_requirement;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::hook_names::HookToolName;
use codex_protocol::error::CodexErr;
use codex_protocol::tool_failure::ToolFailure;
use codex_tools::ToolName;
use futures::future::BoxFuture;
use std::sync::Arc;
pub(crate) use approval_cache::ApprovalResolution;
pub(crate) use approval_cache::ApprovalStore;
pub(crate) use approval_cache::with_cached_approval;
pub(crate) use approval_requirement::ApprovalPrompt;
pub(crate) use approval_requirement::ExecApprovalRequirement;
pub(crate) use approval_requirement::same_exec_authorization_envelope;

#[derive(Clone)]
pub(crate) struct ApprovalCtx<'a> {
    pub session: &'a Arc<Session>,
    pub turn: &'a Arc<TurnContext>,
    pub call_id: &'a str,
    pub retry_reason: Option<String>,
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
    /// What the policy decided about this request before it reached the orchestrator.
    fn exec_approval_requirement<'a>(&self, req: &'a Req) -> &'a ExecApprovalRequirement;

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
    /// Runs once after approval.
    async fn run(&mut self, req: &Req, ctx: &ToolCtx) -> Result<Out, ToolError>;
}
