use std::collections::BTreeMap;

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
use crate::tools::handlers::git_inspection::GitRead;
use crate::tools::handlers::git_inspection::git_read_cancelled;
use crate::tools::handlers::git_inspection::prepare_git_read;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::function_arguments_required;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

const CLASSIFY_PATHS_DESCRIPTION: &str =
    "Classify a batch of literal paths in one local Git repository. Returns independent tracked, ignored, generated and build_output labels: true, false, or null with unknown_reason, each with evidence. Labels are not mutually exclusive: tracked paths are still evaluated with check-ignore --no-index (including global/info excludes and winning negations). tracked means exact live-index membership, not a directory's descendants; tracked_descendants reports those separately. generated uses effective linguist-generated/generated Git attributes and recognized generated-file comment headers in at most the first 8192 bytes/16 lines. build_output uses an explicit build-output Git attribute or a Cargo-created CACHEDIR.TAG in an ancestor within this repository. Attribute set/true means true; unset/false means false; unspecified or other values are not proof. Conflicting declarations yield unknown. No declaration, absent marker, extension, directory name, ignored status or tracked status proves another label false. Directories and missing files can still have Git evidence; headers are not followed through symlinks/junctions. Per-mechanism failures remain errors/unknown rather than erasing independent evidence; path errors reference a shared observation_errors entry when available. Provenance declarations are not generator execution proof; point-in-time observations are not coherent snapshots or source-review coverage. No fetches, filters, hooks or repository writes. Requires access to the local repository. If the result exceeds the delivery budget, split the original path list across calls and account for every path.";
const CLASSIFY_PATHS_PATHS_DESCRIPTION: &str =
    "1-64 literal paths relative to the discovered repository root, not cwd. No absolute, empty, dot, parent or trailing-separator components; at most 4096 UTF-8 bytes/64 components per path. Wildcards are literal.";
const CLASSIFY_PATHS_REPOSITORY_DESCRIPTION: &str =
    "Directory in the repository to inspect, relative to the selected environment cwd or absolute. Defaults to that cwd; Git discovers its worktree root.";
const CLASSIFICATION_OVER_DELIVERY_BUDGET: &str =
    "Path classification exceeds the model delivery budget; nothing was delivered. Split the original path list across calls in the same repository and account for every path.";

pub(crate) struct ClassifyPathsHandler;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    paths: Vec<String>,
    repository: Option<String>,
}

impl ToolExecutor<ToolInvocation> for ClassifyPathsHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("classify_paths")
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(ResponsesApiTool {
            name: "classify_paths".into(),
            description: CLASSIFY_PATHS_DESCRIPTION.into(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                ("paths".into(), JsonSchema { min_items: Some(1), max_items: Some(64), ..JsonSchema::array(JsonSchema::string(None), Some(CLASSIFY_PATHS_PATHS_DESCRIPTION.into())) }),
                ("repository".into(), JsonSchema::string(Some(CLASSIFY_PATHS_REPOSITORY_DESCRIPTION.into()))),
            ]), Some(vec!["paths".into()]), Some(false.into())),
            output_schema: Some(output_schema().into()),
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let classified = async move {
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(FunctionCallError::RespondToModel(function_arguments_required("classify_paths")));
            };
            let args: Arguments = parse_arguments(arguments)?;
            let (environment, cwd) = prepare_git_read(
                &invocation,
                GitRead::Classify(args.repository.as_deref().unwrap_or(".")),
            )
            .await?;
            let result = tokio::select! {
                _ = invocation.cancellation_token.cancelled() => return Err(FunctionCallError::RespondToModel(git_read_cancelled("Path classification"))),
                result = codex_git_utils::classify_paths(cwd, args.paths) => result.map_err(FunctionCallError::RespondToModel)?,
            };
            let mut value = serde_json::to_value(result)
                .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
            value["environment_id"] = json!(environment.environment_id);
            let output = JsonToolOutput::new(value);
            crate::tools::context::ensure_exact_model_delivery(&output, &invocation).map_err(|_| FunctionCallError::RespondToModel(CLASSIFICATION_OVER_DELIVERY_BUDGET.into()))?;
            Ok(boxed_tool_output(output))
        };
        // A read-only Git classification leaves no effects to recover.
        Box::pin(async move {
            classified
                .await
                .map_err(super::read_tool_output::settled_recovery_failure)
        })
    }
}

impl CoreToolRuntime for ClassifyPathsHandler {
    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }
}

fn output_schema() -> serde_json::Value {
    let string = json!({"type":"string"});
    let label = json!({"type":"object","additionalProperties":false,
        "properties":{"value":{"type":["boolean","null"]},"unknown_reason":{"type":["string","null"]},
            "evidence":{"type":"array","items":{"type":"object","additionalProperties":false,
                "properties":{"source":string,"detail":string},"required":["source","detail"]}}},
        "required":["value","evidence","unknown_reason"]});
    json!({"type":"object","additionalProperties":false,
        "properties":{"repository_root":string,"environment_id":string,"labels_independent":{"type":"boolean"},
            "coherent_snapshot_verified":{"type":"boolean"},
            "observation_errors":{"type":"object","additionalProperties":false,
                "properties":{"tracked":string,"ignored":string,"attributes":string}},
            "paths":{"type":"array","items":{"type":"object","additionalProperties":false,
                "properties":{"path":string,"tracked":label,"ignored":label,"generated":label,"build_output":label,
                    "tracked_descendants":{"type":["integer","null"],"minimum":0},"errors":{"type":"array","items":string}},
                "required":["path","tracked","ignored","generated","build_output","tracked_descendants","errors"]}}},
        "required":["repository_root","environment_id","labels_independent","coherent_snapshot_verified","paths"]})
}
