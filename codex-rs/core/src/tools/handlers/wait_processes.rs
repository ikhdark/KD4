//! Observes the builds and edits of all sessions in this checkout.

mod checkout_build;
mod checkout_edits;

use std::path::PathBuf;
use std::time::Duration;

use codex_code_mode::CHECKOUT_EDITS_TIMEOUT_MS;
use codex_code_mode::command_outcome::GroupWaitStatus as WaitStatus;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde_json::json;
use tokio::time::Instant;

use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::function_arguments_required;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use crate::unified_exec::MAX_BACKGROUND_TERMINAL_TIMEOUT_MS;

fn wait_processes_timeout_description() -> String {
    format!("Total wait budget; default {DEFAULT_TIMEOUT_MS}, for checkout_edits {CHECKOUT_EDITS_TIMEOUT_MS}, maximum {MAX_BACKGROUND_TERMINAL_TIMEOUT_MS} milliseconds.")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    checkout_build: Option<checkout_build::Request>,
    checkout_edits: Option<checkout_edits::Request>,
    paths: Option<Vec<PathBuf>>,
    timeout_ms: Option<u64>,
}

const CHECKOUT_EXCLUSIVE: &str =
    "name either checkout_build or checkout_edits; paths belongs to checkout_edits. For a command of your own use manage_process/interact.";

const DEFAULT_TIMEOUT_MS: u64 = 30_000;

pub(crate) struct WaitProcessesHandler;

impl ToolExecutor<ToolInvocation> for WaitProcessesHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("wait_processes")
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        let timeout = JsonSchema {
            minimum: Some(1.into()),
            maximum: Some(MAX_BACKGROUND_TERMINAL_TIMEOUT_MS.into()),
            ..JsonSchema::integer(Some(wait_processes_timeout_description()))
        };
        ToolSpec::Function(ResponsesApiTool {
            name: "wait_processes".into(),
            description: format!(
                "{} {}", checkout_build::DESCRIPTION, checkout_edits::DESCRIPTION,
            ),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::one_of(vec![
                checkout_build::parameters(timeout.clone()),
                checkout_edits::parameters(timeout),
            ], None),
            output_schema: Some(json!({
                "type": "object",
                "required": ["status", "elapsed_ms"],
                "oneOf": [
                    {"required": ["checkout_build", "builds"]},
                    {"required": ["checkout_edits", "others"]}
                ],
                "properties": {
                    "checkout_build": {"enum": checkout_build::BuildStatus::ALL},
                    "builds": {"type": "array", "items": {"type": "object"}},
                    "checkout_edits": {"enum": checkout_edits::EditStatus::ALL},
                    "others": {"type": "array", "items": {"type": "object"}},
                    "status": {"enum": WaitStatus::ALL},
                    "elapsed_ms": {"type": "integer", "minimum": 0}
                }
            }).into()),
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let started = Instant::now();
            // Reject before creating any subscriptions; keep the decoder's
            // field diagnostics separate from accepted-but-invalid handles.
            let refuse = |message: String| {
                crate::tools::handlers::argument_refusal(message, "wait_processes_arguments")
            };
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(refuse(function_arguments_required("manage_process/wait")));
            };
            let args: Arguments = parse_arguments(arguments)?;
            let default = if args.checkout_edits.is_some() { CHECKOUT_EDITS_TIMEOUT_MS } else { DEFAULT_TIMEOUT_MS };
            let timeout_ms = args.timeout_ms.unwrap_or(default);
            if !(1..=MAX_BACKGROUND_TERMINAL_TIMEOUT_MS).contains(&timeout_ms) {
                return Err(refuse(wait_processes_timeout_description()));
            }
            let crate::unified_exec::BoundedWait { deadline, cut_by_caller } = crate::unified_exec::bounded_wait(
                started + Duration::from_millis(timeout_ms),
                invocation.source.nested_deadline(),
            );
            let timeout_status = if cut_by_caller {
                WaitStatus::DeadlineExceeded
            } else {
                WaitStatus::TimedOut
            };
            if args.checkout_build.is_some() == args.checkout_edits.is_some()
                || (args.paths.is_some() && args.checkout_edits.is_none())
            {
                return Err(refuse(CHECKOUT_EXCLUSIVE.into()));
            }
            if let Some(request) = args.checkout_build {
                return Ok(checkout_build::observe(
                    &invocation, request, started, deadline, timeout_status,
                ).await);
            }
            let request = args.checkout_edits.ok_or_else(|| refuse(CHECKOUT_EXCLUSIVE.into()))?;
            checkout_edits::observe(
                &invocation, request, args.paths.unwrap_or_default(), started, deadline, timeout_status,
            ).await.map_err(refuse)
        })
    }
}

impl CoreToolRuntime for WaitProcessesHandler {
    fn only_observes(&self, _payload: &ToolPayload) -> bool {
        true
    }

    fn is_workspace_independent(&self) -> bool {
        // A build can hold the workspace lease while this observer waits for it.
        true
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        // This observer owns no process, and can still report what it saw.
        true
    }
}
