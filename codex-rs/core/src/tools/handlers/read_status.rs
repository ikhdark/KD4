//! Report historical read coverage without opening or revalidating source files.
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
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::wait_for_tool_environment;
use crate::tools::handlers::function_arguments_required;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

const READ_STATUS_PATHS_DESCRIPTION: &str = "1–32 file paths; no source files are read.";
const READ_STATUS_DESCRIPTION: &str =
    "Report obtained snapshot byte coverage from read/recovery history, newest observations first (legacy recency may be unknown). Select query.source_sha256 for an exact historical hash; use returned offsets for more snapshots, ranges, or artifacts. No source reread, freshness check, or semantic-read claim. Missing history is unknown; different hashes are never merged.";
const READ_STATUS_SOURCE_SHA256_DESCRIPTION: &str = "Select the requested source snapshot hash.";
const READ_STATUS_SNAPSHOT_ID_DESCRIPTION: &str =
    "Select an exact returned snapshot identity, including source attribution.";
const READ_STATUS_SNAPSHOT_OFFSET_DESCRIPTION: &str =
    "Continue at next_snapshot_offset; default 0.";
const READ_STATUS_RANGE_OFFSET_DESCRIPTION: &str =
    "Continue at next_range_offset for an exact snapshot; default 0.";
const READ_STATUS_ARTIFACT_OFFSET_DESCRIPTION: &str =
    "Continue at next_artifact_offset for an exact snapshot; default 0.";

pub(crate) struct ReadStatusHandler;

impl ToolExecutor<ToolInvocation> for ReadStatusHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("read_status")
    }

    fn spec(&self) -> ToolSpec {
        let mut paths = JsonSchema::array(
            JsonSchema::string(None),
            Some(READ_STATUS_PATHS_DESCRIPTION.into()),
        );
        paths.min_items = Some(1);
        paths.max_items = Some(32);
        ToolSpec::Function(ResponsesApiTool {
            name: "read_status".into(),
            description: READ_STATUS_DESCRIPTION.into(),
            strict: false, defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                ("paths".into(), paths),
                ("query".into(), JsonSchema::object(BTreeMap::from([
                    ("source_sha256".into(), JsonSchema::string(Some(READ_STATUS_SOURCE_SHA256_DESCRIPTION.into()))),
                    ("snapshot_id".into(), JsonSchema::string(Some(READ_STATUS_SNAPSHOT_ID_DESCRIPTION.into()))),
                    ("snapshot_offset".into(), JsonSchema { minimum: Some(0.into()), maximum: Some(usize::MAX.into()), ..JsonSchema::integer(Some(READ_STATUS_SNAPSHOT_OFFSET_DESCRIPTION.into())) }),
                    ("range_offset".into(), JsonSchema { minimum: Some(0.into()), maximum: Some(usize::MAX.into()), ..JsonSchema::integer(Some(READ_STATUS_RANGE_OFFSET_DESCRIPTION.into())) }),
                    ("artifact_offset".into(), JsonSchema { minimum: Some(0.into()), maximum: Some(usize::MAX.into()), ..JsonSchema::integer(Some(READ_STATUS_ARTIFACT_OFFSET_DESCRIPTION.into())) }),
                ]), None, Some(false.into()))),
            ]), Some(vec!["paths".into()]), Some(false.into())),
            output_schema: Some(json!({"type":"object", "properties":{
                "paths":{"type":"array", "items":{"type":"object"}}, "scope":{"type":"string"}},
                "required":["paths","scope"], "additionalProperties":false}).into()),
        })
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let observed = async move {
            if codex_sandboxing::retrieval_fixture().is_some() {
                return Err(FunctionCallError::RespondToModel(
                    "read_status is unavailable for fixture reads".into(),
                ));
            }
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Args {
                paths: Vec<String>,
                #[serde(default)]
                query: crate::tool_history::ReadStatusQuery,
            }
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(FunctionCallError::RespondToModel(function_arguments_required("read_status")));
            };
            let args: Args = parse_arguments(arguments)?;
            if args.paths.is_empty()
                || args.paths.len() > 32
                || args.paths.iter().any(|path| path.trim().is_empty())
            {
                return Err(FunctionCallError::RespondToModel(
                    "read_status requires 1–32 nonempty paths".into(),
                ));
            }
            let environment = wait_for_tool_environment(
                &invocation.step_context.environments,
                &invocation.cancellation_token,
            )
            .await?
            .ok_or_else(|| {
                FunctionCallError::RespondToModel(
                    "read_status requires a selected execution environment.".into(),
                )
            })?;
            let paths = args
                .paths
                .iter()
                .map(|path| {
                    environment
                        .cwd()
                        .join(path)
                        .map(|path| std::path::PathBuf::from(path.inferred_native_path_string()))
                        .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let history = invocation.session.clone_history().await;
            let result =
                history.read_status_page(&paths, Some(&environment.environment_id), &args.query);
            Ok(boxed_tool_output(JsonToolOutput::new(result)))
        };
        // Status pages only read recorded history; nothing is left to recover.
        Box::pin(async move {
            observed
                .await
                .map_err(super::read_tool_output::settled_recovery_failure)
        })
    }
}

impl CoreToolRuntime for ReadStatusHandler {}
