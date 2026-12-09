/*
Module: orchestrator

Central place for approvals and sandbox selection. Each ToolRuntime gets one
attempt; a completed sandbox-denial result does not prove replay is safe.
*/
use crate::hook_runtime::run_permission_request_hooks;
use crate::tools::flat_tool_name;
use crate::tools::sandboxing::ApprovalCtx;
use crate::tools::sandboxing::ExecApprovalRequirement;
use crate::tools::sandboxing::SandboxAttempt;
use crate::tools::sandboxing::ToolCtx;
use crate::tools::sandboxing::ToolError;
use crate::tools::sandboxing::ToolRuntime;
use crate::tools::sandboxing::command_permission_profile;
use crate::tools::sandboxing::default_exec_approval_requirement;
use codex_hooks::PermissionRequestDecision;
use codex_otel::ToolDecisionSource;
use codex_protocol::error::CodexErr;
use codex_protocol::error::SandboxErr;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use std::time::Instant;

pub(crate) struct ToolOrchestrator;

pub(crate) struct OrchestratorRunResult<Out> {
    pub output: Out,
}

impl ToolOrchestrator {
    pub fn new() -> Self {
        Self
    }

    async fn run_attempt<Rq, Out, T>(
        tool: &mut T,
        req: &Rq,
        tool_ctx: &ToolCtx,
        attempt: &SandboxAttempt<'_>,
    ) -> Result<Out, ToolError>
    where
        T: ToolRuntime<Rq, Out>,
    {
        let timing = tool_ctx.turn.turn_timing_state.begin_tool_execution();
        let result = tool.run(req, attempt, tool_ctx).await;
        drop(timing);
        result
    }

    pub async fn run<Rq, Out, T>(
        &mut self,
        tool: &mut T,
        req: &Rq,
        tool_ctx: &ToolCtx,
        turn_ctx: &crate::session::turn_context::TurnContext,
        approval_policy: AskForApproval,
    ) -> Result<OrchestratorRunResult<Out>, ToolError>
    where
        T: ToolRuntime<Rq, Out>,
    {
        let otel = turn_ctx.session_telemetry.clone();
        let otel_tn = flat_tool_name(&tool_ctx.tool_name).into_owned();
        let otel_ci = &tool_ctx.call_id;

        // Root and worker commands share the inherited turn permissions and the
        // same approval and managed-policy path.
        let permissions = command_permission_profile(turn_ctx);

        // 1) Approval. Existing prohibitions and approval policy remain in force.
        let file_system_sandbox_policy = permissions.file_system_sandbox_policy();
        let requirement = tool.exec_approval_requirement(req).unwrap_or_else(|| {
            default_exec_approval_requirement(approval_policy, &file_system_sandbox_policy)
        });
        match &requirement {
            ExecApprovalRequirement::Skip { .. } => {
                otel.tool_decision(
                    &otel_tn,
                    otel_ci,
                    &ReviewDecision::Approved,
                    ToolDecisionSource::Config,
                );
            }
            ExecApprovalRequirement::Forbidden { reason, source } => {
                otel.tool_decision(&otel_tn, otel_ci, &ReviewDecision::Denied, ToolDecisionSource::Config);
                return Err(approval_denial(reason.clone(), source));
            }
            ExecApprovalRequirement::ClassificationFailed { reason } => {
                return Err(approval_refusal(ToolFailureCode::Failed, reason.clone()));
            }
            ExecApprovalRequirement::NeedsApproval { reason, .. } => {
                let approval_ctx = ApprovalCtx {
                    session: &tool_ctx.session,
                    turn: &tool_ctx.turn,
                    call_id: &tool_ctx.call_id,
                    retry_reason: reason.clone(),
                    network_approval_context: None,
                };
                let decision = Self::request_approval(
                    tool,
                    req,
                    tool_ctx.call_id.as_str(),
                    approval_ctx,
                    tool_ctx,
                    &otel,
                )
                .await?;

                Self::reject_if_not_approved(decision).await?;
            }
        }

        // Approval and effective policy admission are independent gates.
        let initial_attempt = SandboxAttempt {
            codex_home: &turn_ctx.config.codex_home,
            permission_profile: turn_ctx.permission_profile(),
        };

        let initial_attempt_start = Instant::now();
        let first_result = Self::run_attempt(tool, req, tool_ctx, &initial_attempt).await;
        let initial_duration = initial_attempt_start.elapsed();
        match first_result {
            Ok(out) => {
                // We have a successful initial result
                Ok(OrchestratorRunResult {
                    output: out,
                })
            }
            Err(err) => {
                if let Some(outcome) = sandbox_outcome_from_tool_error(&err) {
                    otel.sandbox_outcome(
                        &otel_tn,
                        otel_ci,
                        outcome,
                        initial_duration,
                        /*escalated_duration*/ None,
                    );
                }
                Err(err)
            }
        }
    }

    // PermissionRequest hooks take top precedence for answering approval
    // prompts. If no matching hook returns a decision, fall back to the
    // normal user approval path.
    async fn request_approval<Rq, Out, T>(
        tool: &mut T,
        req: &Rq,
        permission_request_run_id: &str,
        approval_ctx: ApprovalCtx<'_>,
        tool_ctx: &ToolCtx,
        otel: &codex_otel::SessionTelemetry,
    ) -> Result<ReviewDecision, ToolError>
    where
        T: ToolRuntime<Rq, Out>,
    {
        if let Some(permission_request) = tool.permission_request_payload(req) {
            let tool_name = flat_tool_name(&tool_ctx.tool_name);
            match run_permission_request_hooks(
                approval_ctx.session,
                approval_ctx.turn,
                permission_request_run_id,
                permission_request,
                tool.permission_request_cwd(req),
            )
            .await
            {
                Some(PermissionRequestDecision::Allow) => {
                    let decision = ReviewDecision::Approved;
                    otel.tool_decision(
                        tool_name.as_ref(),
                        &tool_ctx.call_id,
                        &decision,
                        ToolDecisionSource::PermissionHook,
                    );
                    return Ok(decision);
                }
                Some(PermissionRequestDecision::Deny { message }) => {
                    let decision = ReviewDecision::Denied;
                    otel.tool_decision(
                        tool_name.as_ref(),
                        &tool_ctx.call_id,
                        &decision,
                        ToolDecisionSource::PermissionHook,
                    );
                    return Err(approval_denial(message, "permission_request_hook"));
                }
                None => {}
            }
        }

        let resolution = tool.start_approval_async(req, approval_ctx).await;
        let tool_name = flat_tool_name(&tool_ctx.tool_name);
        otel.tool_decision(
            tool_name.as_ref(),
            &tool_ctx.call_id,
            &resolution.decision,
            resolution.source,
        );
        Ok(resolution.decision)
    }

    async fn reject_if_not_approved(decision: ReviewDecision) -> Result<(), ToolError> {
        match decision {
            ReviewDecision::Denied => Err(approval_denial("rejected by user", "approval_response")),
            ReviewDecision::Abort => Err(approval_refusal(ToolFailureCode::Cancelled, "approval was aborted")),
            ReviewDecision::Approved
            | ReviewDecision::ApprovedExecpolicyAmendment { .. }
            | ReviewDecision::ApprovedForSession => Ok(()),
            ReviewDecision::NetworkPolicyAmendment { .. } => {
                let mut failure = ToolFailure::no_effects(
                    ToolFailureCode::RequiredOperationBlocked,
                    "managed network proxy support was removed; network policy amendments cannot be enforced",
                );
                failure.details = Some(serde_json::json!({"unavailable": "network_policy_amendment"}));
                Err(ToolError::ApprovalRefused(Box::new(failure)))
            }
        }
    }
}

fn approval_refusal(code: ToolFailureCode, message: impl Into<String>) -> ToolError {
    ToolError::ApprovalRefused(Box::new(ToolFailure::no_effects(code, message)))
}

fn approval_denial(message: impl Into<String>, source: &'static str) -> ToolError {
    let failure = codex_tools::FunctionCallError::permission_denied_before_execution(
        message, source, "tool_execution_approval",
    ).failure();
    ToolError::ApprovalRefused(Box::new(failure))
}

fn sandbox_outcome_from_tool_error(err: &ToolError) -> Option<&'static str> {
    match err {
        ToolError::Codex(CodexErr::Sandbox(SandboxErr::Denied { .. })) => Some("denied"),
        ToolError::Codex(CodexErr::Sandbox(SandboxErr::Timeout { .. })) => Some("timed_out"),
        ToolError::Codex(CodexErr::Sandbox(SandboxErr::Signal(_))) => Some("signal"),
        _ => None,
    }
}
