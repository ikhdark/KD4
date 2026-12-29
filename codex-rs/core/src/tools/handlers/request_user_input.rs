//! Asks the user a question and returns the accepted answer.

mod arguments;

use crate::FunctionCallError;
use crate::state::AcceptedUserInput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use codex_tools::builtin_specs::REQUEST_USER_INPUT_TOOL_NAME;
use codex_tools::builtin_specs::create_request_user_input_tool;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutionTiming;
use crate::tools::registry::ToolExecutor;
use crate::tools::handlers::unsupported_payload;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::JsonToolOutput;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use arguments::parse_tool_args;

pub struct RequestUserInputHandler;

impl ToolExecutor<ToolInvocation> for RequestUserInputHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(REQUEST_USER_INPUT_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        create_request_user_input_tool()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl RequestUserInputHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let session = &invocation.session;
        let turn = &invocation.step_context.turn;
        if !turn.supports_interactive_user_input() {
            return Err(user_input_not_started(
                ToolFailureCode::Failed,
                "request_user_input is unavailable in this noninteractive session",
                "noninteractive_session",
            ));
        }
        let arguments = match &invocation.payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(FunctionCallError::RespondToModel(unsupported_payload(REQUEST_USER_INPUT_TOOL_NAME)));
            }
        };

        let args = parse_tool_args(arguments)?;
        // A user-owned decision stays pending even if no plan has been recorded.
        let AcceptedUserInput { response, decision_id } = session
            .request_user_input(turn.as_ref(), invocation.call_id.clone(), args)
            .await
            .map_err(|_| {
                FunctionCallError::RespondToModel(format!(
                    "{REQUEST_USER_INPUT_TOOL_NAME} could not persist the accepted response"
                ))
            })?
            .ok_or_else(|| {
                FunctionCallError::RespondToModel(format!(
                    "{REQUEST_USER_INPUT_TOOL_NAME} was cancelled before receiving a response"
                ))
            })?;

        let content = serde_json::to_value(&response).map_err(|err| FunctionCallError::Fatal(format!("failed to serialize {REQUEST_USER_INPUT_TOOL_NAME} response: {err}")))?;
        let output = JsonToolOutput::new(content);
        Ok(boxed_tool_output(match decision_id {
            Some(id) => output.with_sampling_request_signal(serde_json::json!({"accepted_decision_id": id})),
            None => output,
        }))
    }
}

fn user_input_not_started(
    code: ToolFailureCode,
    message: impl Into<String>,
    kind: &str,
) -> FunctionCallError {
    FunctionCallError::structured(ToolFailure::handler_refusal(code, message, kind))
}

impl CoreToolRuntime for RequestUserInputHandler {
    fn tool_execution_timing(&self) -> ToolExecutionTiming {
        ToolExecutionTiming::Interactive
    }
}
