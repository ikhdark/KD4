use codex_extension_api::ToolCallOutcome;
use codex_protocol::protocol::HookEventName;
use codex_tools::ToolName;
use codex_utils_output_truncation::truncate_text_to_token_ceiling;
use crate::FunctionCallError;
use crate::hook_runtime::PreToolUseHookResult;
use crate::hook_runtime::run_pre_tool_use_hooks;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::ParsedFunctionArguments;
use crate::tools::handlers::with_parsed_function_arguments;
use std::sync::Arc;
use std::time::Instant;
use super::record_lifecycle_phase;
use super::tool_not_registered_failure;
use super::ToolRegistry;

tokio::task_local! {
    pub(super) static PREPARED_HOOK_INPUT: Option<String>;
}

pub(crate) async fn with_prepared_hook_input<F: std::future::Future>(
    notice: Option<String>,
    future: F,
) -> F::Output {
    PREPARED_HOOK_INPUT.scope(notice, future).await
}

pub(super) struct HookInputError {
    pub(super) error: FunctionCallError,
    pub(super) outcome: ToolCallOutcome,
}

impl From<FunctionCallError> for HookInputError {
    fn from(error: FunctionCallError) -> Self {
        Self {
            error,
            outcome: ToolCallOutcome::Blocked,
        }
    }
}

impl ToolRegistry {
    pub(crate) fn post_tool_use_hook_may_run(&self, invocation: &ToolInvocation) -> bool {
        if !invocation
            .session
            .hooks()
            .has_handler_for(HookEventName::PostToolUse)
        {
            return false;
        }
        self.tools
            .get(&invocation.tool_name)
            .and_then(|tool| tool.runtime().post_tool_use_hook_name(invocation))
            .is_some_and(|name| {
                !invocation
                    .session
                    .hooks()
                    .plan_post_tool_use(name.name(), name.matcher_aliases())
                    .is_empty()
            })
    }

    /// Whether a configured PreToolUse handler can select this call. Matcher
    /// aware, so a hook scoped to one tool leaves every other tool's dispatch
    /// shortcuts enabled. Unregistered tools never reach PreToolUse.
    pub(crate) fn pre_tool_use_hook_may_run(
        &self,
        hooks: &codex_hooks::Hooks,
        name: &ToolName,
        payload: &ToolPayload,
    ) -> bool {
        if !hooks.has_handler_for(HookEventName::PreToolUse) {
            return false;
        }
        self.tools
            .get(name)
            .and_then(|tool| tool.runtime().pre_tool_use_hook_name(name, payload))
            .is_some_and(|hook_name| {
                hooks.has_pre_tool_use_handler_for(hook_name.name(), hook_name.matcher_aliases())
            })
    }
}

impl ToolRegistry {
    pub(crate) async fn prepare_hook_input(
        &self,
        invocation: ToolInvocation,
    ) -> Result<(ToolInvocation, Option<String>), FunctionCallError> {
        self.prepare_hook_input_with_outcome(invocation)
            .await
            .map_err(|failure| failure.error)
    }

    pub(super) async fn prepare_hook_input_with_outcome(
        &self,
        mut invocation: ToolInvocation,
    ) -> Result<(ToolInvocation, Option<String>), HookInputError> {
        if let Some(reason) = invocation.step_context.turn.post_tool_stop_reason.get() {
            return Err(FunctionCallError::RespondToModel(format!(
                "Tool call not run: a PostToolUse hook stopped this turn: {reason}"
            ))
            .into());
        }
        let original_name = invocation.tool_name.clone();
        if let Some(registered) = self.tools.get(&invocation.tool_name) {
            invocation = registered.runtime().prepare_invocation(invocation).await?;
            if !self.tools.contains_key(&invocation.tool_name) {
                return Err(tool_not_registered_failure(
                    "expanded tool operation is not available in this session".into(),
                    codex_protocol::tool_failure::ToolFailureCode::Failed,
                )
                .into());
            }
        }
        let expansion_notice = (invocation.tool_name != original_name).then(|| {
            format!(
                "Resolved `{original_name}` through `{}` with its normal execution policy.",
                invocation.tool_name
            )
        });
        if !self.pre_tool_use_hook_may_run(
            &invocation.session.hooks(),
            &invocation.tool_name,
            &invocation.payload,
        ) {
            return Ok((invocation, expansion_notice));
        }
        let Some(registered) = self.tools.get(&invocation.tool_name) else {
            return Ok((invocation, expansion_notice));
        };
        let tool = registered.runtime();
        let parsed = ParsedFunctionArguments::from_payload(&invocation.payload);
        let payload = with_parsed_function_arguments(parsed.clone(), async {
            tool.pre_tool_use_payload(&invocation)
        })
        .await;
        let Some(payload) = payload else {
            return Ok((invocation, expansion_notice));
        };
        crate::tools::router::authorize_bound_typed_tool_call(
            &invocation.session,
            &invocation.step_context,
            &invocation.tool_name,
            &invocation.payload,
            registered.authorization_class(),
            &tool.semantic_tool_name().name,
            false,
        ).await?;
        let tool_cwd = tool.pre_tool_use_cwd(&invocation);
        let started = Instant::now();
        let hook_invocation = invocation.clone();
        let result = crate::tools::parallel::run_workspace_hook(
            Arc::clone(&invocation.session),
            Arc::clone(&invocation.step_context.turn),
            Arc::clone(&invocation.tracker),
            invocation.cancellation_token.clone(),
            async move {
                run_pre_tool_use_hooks(
                    &hook_invocation.session,
                    &hook_invocation.step_context.turn,
                    hook_invocation.call_id,
                    &payload.tool_name,
                    &payload.tool_input,
                    tool_cwd,
                )
                .await
            },
        )
        .await?;
        record_lifecycle_phase(&invocation, "pre_hooks", started);
        match result {
            PreToolUseHookResult::Blocked(message) => Err(
                FunctionCallError::permission_denied_before_execution(
                    message,
                    "pre_tool_use_hook",
                    "tool_call",
                )
                .into(),
            ),
            PreToolUseHookResult::ContextRecordingFailed(message) => {
                use codex_protocol::tool_failure::ToolFailure;
                use codex_protocol::tool_failure::ToolFailureCode;

                Err(HookInputError {
                    error: FunctionCallError::structured(ToolFailure::new(
                        ToolFailureCode::UncertainEffects,
                        message,
                    )),
                    outcome: ToolCallOutcome::Failed {
                        handler_executed: false,
                    },
                })
            }
            PreToolUseHookResult::Continue {
                updated_input: None,
            } => Ok((invocation, expansion_notice)),
            PreToolUseHookResult::Continue {
                updated_input: Some(updated),
            } => {
                let notice = format!(
                    "PreToolUse hook changed the input for tool `{}` (call `{}`). The tool will receive this input: {}",
                    invocation.tool_name,
                    invocation.call_id,
                    truncate_text_to_token_ceiling(&updated.to_string(), 512)
                );
                invocation = with_parsed_function_arguments(parsed, async {
                    tool.with_updated_hook_input(invocation, updated)
                })
                .await?;
                Ok((invocation, Some(notice)))
            }
        }
    }
}
