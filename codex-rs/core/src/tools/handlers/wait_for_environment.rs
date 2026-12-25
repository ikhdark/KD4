use std::collections::BTreeMap;

use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::unsupported_payload;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

const WAIT_FOR_ENVIRONMENT_DESCRIPTION: &str =
    "Wait for environment readiness only. Filesystem tools already wait internally for the local environment: call the desired available operation directly instead of waiting first. Use this tool for readiness-only requests or when the desired tool surface is unavailable.";
const WAIT_FOR_ENVIRONMENT_TOOL_NAME: &str = "wait_for_environment";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitForEnvironmentArgs {}

pub(crate) struct WaitForEnvironmentHandler;

impl ToolExecutor<ToolInvocation> for WaitForEnvironmentHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(WAIT_FOR_ENVIRONMENT_TOOL_NAME)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        // Readiness waits observe an already-started environment; they do not
        // mutate the workspace or need the global exclusive admission lease.
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(ResponsesApiTool {
            name: WAIT_FOR_ENVIRONMENT_TOOL_NAME.to_string(),
            description: WAIT_FOR_ENVIRONMENT_DESCRIPTION.to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(
                BTreeMap::new(),
                /*required*/ None,
                /*additional_properties*/ Some(false.into()),
            ),
            output_schema: None,
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let ToolInvocation {
                payload,
                step_context,
                cancellation_token,
                ..
            } = invocation;
            let arguments = match payload {
                ToolPayload::Function { arguments } => arguments,
                _ => {
                    return Err(FunctionCallError::Fatal(unsupported_payload(WAIT_FOR_ENVIRONMENT_TOOL_NAME)));
                }
            };
            let _: WaitForEnvironmentArgs = parse_arguments(&arguments)
                .map_err(super::read_tool_output::settled_recovery_failure)?;
            let ready = super::wait_for_tool_environment(
                &step_context.environments,
                &cancellation_token,
            ).await;
            let environment = match ready {
                Ok(Some(environment)) => environment,
                Ok(None) => return Err(super::read_tool_output::settled_recovery_failure(
                    FunctionCallError::RespondToModel("No local execution environment is available.".into()),
                )),
                Err(error) => return Ok(boxed_tool_output(FunctionToolOutput::from_text(
                    format!("The local execution environment is unavailable: {error}"),
                    Some(false),
                ))),
            };
            Ok(boxed_tool_output(JsonToolOutput::new(json!({
                "environment_id": environment.environment_id,
                "status": "ready",
            }))))
        })
    }
}

impl CoreToolRuntime for WaitForEnvironmentHandler {
    fn delegates_workspace_admission(&self) -> bool {
        // The already-started environment owns readiness and startup admission.
        // Do not retain a checkout lease while only observing that owner.
        true
    }
}

