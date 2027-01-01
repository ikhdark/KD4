//! Owns the rust_graph tool: names in the Rust sources that nothing declares. inspect_code answers questions about symbols.

use std::collections::BTreeMap;
use std::time::Duration;

use codex_source_graph::Unavailable;
use codex_source_graph::causes;
use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::function_arguments_required;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::tool_environment::MISSING_ENVIRONMENT;
use crate::tools::handlers::wait_for_tool_environment;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use crate::tools::source_graph::Failure;
use crate::tools::source_graph::ask;

const DESCRIPTION: &str = concat!(
    "List every name in the Rust sources of a Cargo workspace that nothing declares, over all packages at once, grouped by cause, as the files are on disk and without compiling. ",
    "After a patch and after a failed build KD4 reports it by itself. ",
    "Method calls, trait bounds, types and borrows are not resolved, and names in macro input are not reported. ",
    "An empty missing list does not show that the code compiles.",
);
const PATH_DESCRIPTION: &str = "A folder or file in the workspace. Default: the working directory.";
const NO_WORKSPACE: &str = "no Cargo.toml at or above this path. Pass path, such as the folder of the Cargo workspace.";
const OUT_OF_TIME: &str = "the workspace was not read completely in time. What was read is kept, so the same call can succeed now.";
const WORKER_FAILED: &str = "the source graph worker failed";

const BUDGET: Duration = Duration::from_secs(25);
const MAX_CAUSES: usize = 100;

pub(crate) struct RustGraphHandler;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    path: Option<String>,
}

impl ToolExecutor<ToolInvocation> for RustGraphHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("rust_graph")
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(ResponsesApiTool {
            name: "rust_graph".into(),
            description: DESCRIPTION.into(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                ("path".into(), JsonSchema::string(Some(PATH_DESCRIPTION.into())).allow_null()),
            ]), None, Some(false.into())),
            output_schema: None,
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            // The tool only reads, so a failure leaves nothing to settle.
            let refuse = |message| super::read_tool_output::settled_recovery_failure(FunctionCallError::RespondToModel(message));
            let fail = |message: String| refuse(format!("inspect_files/rust_graph: {message}"));
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(refuse(function_arguments_required("inspect_files/rust_graph")));
            };
            let arguments: Arguments = parse_arguments(arguments)?;
            let token = &invocation.cancellation_token;
            let environment = wait_for_tool_environment(&invocation.step_context.environments, token).await?
                .ok_or_else(|| fail(MISSING_ENVIRONMENT.into()))?;
            let local = |path: &str| {
                let path = environment.cwd().join(path).map_err(|error| fail(error.to_string()))?;
                let path = path.to_abs_path().map_err(|error| fail(error.to_string()))?;
                Ok::<_, FunctionCallError>(path.as_path().to_path_buf())
            };
            let given = arguments.path.as_deref().map(local).transpose()?;
            let directory = match &given {
                Some(path) if path.is_file() => path.parent().unwrap_or(path).to_path_buf(),
                Some(path) => path.clone(),
                None => local(".")?,
            };
            let asked = ask(directory, BUDGET, move |graph, left| {
                let mut causes = causes(graph.unresolved(left)?);
                let omitted = causes.len().saturating_sub(MAX_CAUSES);
                causes.truncate(MAX_CAUSES);
                Some(json!({"missing": causes, "omitted": omitted, "workspace": graph.root(), "coverage": graph.coverage()}))
            });
            let answer = tokio::select! {
                biased;
                _ = token.cancelled() => return Err(fail("cancelled".into())),
                answer = asked => answer.map_err(|failure| fail(match failure {
                    Failure::Unavailable(Unavailable::NoWorkspace) => NO_WORKSPACE.into(),
                    Failure::Unavailable(Unavailable::OutOfTime) => OUT_OF_TIME.into(),
                    Failure::Worker => WORKER_FAILED.into(),
                }))?,
            };
            let result = JsonToolOutput::new(answer);
            crate::tools::context::ensure_exact_model_delivery(&result, &invocation)?;
            Ok(boxed_tool_output(result))
        })
    }
}

impl CoreToolRuntime for RustGraphHandler {
    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }
}
