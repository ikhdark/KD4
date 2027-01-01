//! The git_blame tool: which commits touched each line range of a batch.

use std::collections::BTreeMap;

use codex_git_utils::HistoryRange;
use codex_git_utils::LineHistoryRequest;
use codex_git_utils::LineHistoryStatus;
use codex_git_utils::MAX_HISTORY_COMMITS;
use codex_git_utils::MAX_HISTORY_PATCH_BYTES;
use codex_git_utils::MAX_HISTORY_RANGES;
use codex_git_utils::SegmentKind;
use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::function_arguments_required;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::git_inspection::prepare_git_read;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

const GIT_BLAME_DESCRIPTION: &str = concat!(
    "To check why lines exist before removing or weakening them, pass every {path,start,end} of the edit in ranges. ",
    "Each row then answers separately: the commits that touched the range (newest first: commit_oid, date, subject, hunk_bytes, hunks), following renames and text moved or split from another file. ",
    "Its lines count in the working tree and are compared with HEAD, returned as commit_oid. segments say which lines are unchanged, edited, added, removed or moved_or_copied. ",
    "New files, uncommitted lines and bad ranges are answers (status), not failures. ",
    "history_complete excludes shallow history, unanswered rows, incomplete move searches and omitted commits. ",
    "Move matching is heuristic. hunks is one diff string, whole or absent: absent means over the byte budget or not in commits. ",
    "Files with filter/working-tree-encoding/ident attributes are unavailable. ",
    "A missing repository or object is an explicit unavailable_reason, not a no-change result. ",
    "No fetching, filters/textconv, hooks, writes to the repository or author-intent inference. ",
    "This does not read source text for review coverage: use read_file (with the returned commit_oid for committed source) and prioritize missing source reads over blame.",
);
const GIT_BLAME_PATH_DESCRIPTION: &str =
    "Repository-root-relative path; no traversal or absolute paths.";
const GIT_BLAME_START_DESCRIPTION: &str = "First line, inclusive, one-based.";
const GIT_BLAME_END_DESCRIPTION: &str = "Last line, inclusive.";
const GIT_BLAME_RANGES_DESCRIPTION: &str = "1-64 line ranges whose commit history to return.";
const GIT_BLAME_PATCH_BYTES_DESCRIPTION: &str =
    "Hunk bytes shared by all rows; default and maximum 131072. Hunks that do not fit are left out whole; hunk_bytes keeps their size.";
const GIT_BLAME_COMMITS_DESCRIPTION: &str =
    "Up to 64 full commit_oid values that alone get hunks, to fetch hunks of at most 131072 bytes that an earlier answer left out. Values no row lists come back in commits_not_found.";
const GIT_BLAME: &str = "inspect_git/blame";
const CANCELLED: &str = "inspect_git/blame was cancelled; it writes nothing";
const _: () = assert!(MAX_HISTORY_RANGES == 64 && MAX_HISTORY_COMMITS == 64 && MAX_HISTORY_PATCH_BYTES == 131072);

pub(crate) struct GitBlameHandler;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    ranges: Vec<HistoryRange>,
    #[serde(default)]
    commits: Vec<String>,
    max_patch_bytes: Option<usize>,
}

fn output_schema() -> Value {
    let range = json!({"type":"object","additionalProperties":false,
        "properties":{"start":{"type":"integer"},"end":{"type":"integer"}},"required":["start","end"]});
    let nullable_string = json!({"type":["string","null"]});
    json!({"type":"object","additionalProperties":false,"properties":{
        "repository_root":nullable_string,"commit_oid":nullable_string,
        "shallow":{"type":"boolean"},"history_complete":{"type":"boolean"},"unavailable_reason":nullable_string,
        "commits_not_found":{"type":"array","items":{"type":"string"}},
        "rows":{"type":"array","items":{"type":"object","additionalProperties":false,"properties":{
            "path":{"type":"string"},"start":{"type":"integer"},"end":{"type":"integer"},
            "status":{"type":"string","enum":LineHistoryStatus::ALL},
            "tracked":{"type":"boolean"},"line_count":{"type":"integer"},"reason":{"type":"string"},
            "segments":{"type":"array","items":{"type":"object","additionalProperties":false,"properties":{
                "kind":{"type":"string","enum":SegmentKind::ALL},"lines":range,
                "committed_path":{"type":"string"},"committed":range
            },"required":["kind"]}},
            "commits":{"type":"array","items":{"type":"object","additionalProperties":false,"properties":{
                "commit_oid":{"type":"string"},"date":{"type":"string"},"subject":{"type":"string"},
                "hunks":{"type":"string"},"hunk_bytes":{"type":"integer"}
            },"required":["commit_oid","date","subject","hunk_bytes"]}},
            "commits_complete":{"type":"boolean"}
        },"required":["path","start","end","status","segments","commits","commits_complete"]}}
    },"required":["repository_root","commit_oid","shallow","history_complete","rows","unavailable_reason"]})
}

impl ToolExecutor<ToolInvocation> for GitBlameHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("git_blame")
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(ResponsesApiTool {
            name: "git_blame".into(),
            description: GIT_BLAME_DESCRIPTION.into(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                ("ranges".into(), JsonSchema { min_items: Some(1), max_items: Some(MAX_HISTORY_RANGES as u64), ..JsonSchema::array(JsonSchema::object(BTreeMap::from([
                    ("path".into(), JsonSchema::string(Some(GIT_BLAME_PATH_DESCRIPTION.into()))),
                    ("start".into(), JsonSchema::integer(Some(GIT_BLAME_START_DESCRIPTION.into()))),
                    ("end".into(), JsonSchema::integer(Some(GIT_BLAME_END_DESCRIPTION.into()))),
                ]), Some(vec!["path".into(), "start".into(), "end".into()]), Some(false.into())), Some(GIT_BLAME_RANGES_DESCRIPTION.into())) }),
                ("commits".into(), JsonSchema { max_items: Some(MAX_HISTORY_COMMITS as u64), ..JsonSchema::array(JsonSchema::string(None), Some(GIT_BLAME_COMMITS_DESCRIPTION.into())) }),
                ("max_patch_bytes".into(), JsonSchema { minimum: Some(0.into()), ..JsonSchema::integer(Some(GIT_BLAME_PATCH_BYTES_DESCRIPTION.into())) }),
            ]), Some(vec!["ranges".into()]), Some(false.into())),
            output_schema: Some(crate::tools::context::exact_or_retained_output_schema(output_schema()).into()),
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let blamed = async move {
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(FunctionCallError::RespondToModel(function_arguments_required(GIT_BLAME)));
            };
            let args: Arguments = parse_arguments(arguments)?;
            let cwd = prepare_git_read(&invocation, GIT_BLAME).await?;
            let history = codex_git_utils::line_history(cwd, LineHistoryRequest {
                ranges: args.ranges,
                commits: args.commits,
                max_patch_bytes: args.max_patch_bytes.unwrap_or(MAX_HISTORY_PATCH_BYTES).min(MAX_HISTORY_PATCH_BYTES),
            });
            let history = tokio::select! {
                _ = invocation.cancellation_token.cancelled() => return Err(FunctionCallError::RespondToModel(CANCELLED.into())),
                result = history => result.map_err(FunctionCallError::RespondToModel)?,
            };
            let output = serde_json::to_value(history)
                .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
            crate::tools::context::deliver_exact_or_retain(JsonToolOutput::new(output), &invocation).await
        };
        // A read-only Git observation leaves no effects.
        Box::pin(async move {
            blamed
                .await
                .map_err(super::read_tool_output::settled_recovery_failure)
        })
    }
}

impl CoreToolRuntime for GitBlameHandler {
    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }
}
