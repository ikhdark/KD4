use std::collections::BTreeMap;

use codex_git_utils::BlameAttribution;
use codex_git_utils::BlameSource;
use codex_git_utils::MAX_BLAME_LINES;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::git_inspection::GitRead;
use crate::tools::handlers::git_inspection::git_observation_output;
use crate::tools::handlers::git_inspection::prepare_git_read;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::function_arguments_required;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

const GIT_BLAME_DESCRIPTION: &str = concat!(
    "Secondary Git attribution for one repository-root-relative regular UTF-8 file and a one-based inclusive line range (maximum 200 lines; file limit 8 MiB). ",
    "revision defaults to HEAD and resolves once to an immutable commit. ",
    "source:revision (default) blames that committed blob, ignoring working-tree edits; source:working_tree captures current bytes and blames them against that resolved commit with Git's built-in EOL normalization (as in inspect_git/diff), following index-tracked renames and marking changed/new lines working_tree with no commit attribution. ",
    "Working-tree attribution is explicitly unavailable for files with filter/working-tree-encoding/ident attributes or a path .gitattributes present in the index but missing or unreadable in the working tree, during a merge, or for untracked paths that are not exactly a file of this repository (case, symlinked directory, submodule). ",
    "blob_oid identifies the blamed content (after EOL normalization); working-tree blobs are not written to Git and may not remain current. ",
    "Groups bind final ranges to original paths/line starts and commit IDs; zero-OID pseudo-commits are never committed authorship. ",
    "Missing repositories/revisions/objects/files or exhausted history are explicit unavailable_reason, not clean/no-change results. ",
    "Boundary commits with unavailable parents are unavailable_history, not definitive origins; true roots remain committed. ",
    "range_complete measures requested-line coverage; history_complete is separate. ",
    "No fetching, filters/textconv, hooks, writes to the repository or author-intent inference. ",
    "Local environments with full disk read access only. ",
    "This does not read source text for review coverage: use read_file (with the returned commit_oid for committed source) and prioritize missing source reads over blame.",
);
const GIT_BLAME_PATH_DESCRIPTION: &str =
    "Repository-root-relative path; no traversal or absolute paths.";
const GIT_BLAME_START_DESCRIPTION: &str = "First line, inclusive, one-based.";
const GIT_BLAME_END_DESCRIPTION: &str = "Last line, inclusive; at most 200 requested lines.";
const GIT_BLAME_REVISION_DESCRIPTION: &str =
    "Commit revision resolved once; default HEAD, including the working-tree baseline.";
const GIT_BLAME_SOURCE_DESCRIPTION: &str =
    "Default revision; working_tree explicitly opts into captured uncommitted bytes.";

pub(crate) struct GitBlameHandler;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    path: String,
    start: usize,
    end: usize,
    revision: Option<String>,
    source: Option<BlameSource>,
}

impl ToolExecutor<ToolInvocation> for GitBlameHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("git_blame")
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        let range = json!({"type":"object","additionalProperties":false,
            "properties":{"start":{"type":"integer","minimum":1},"end":{"type":"integer","minimum":1}},
            "required":["start","end"]});
        let nullable_string = json!({"type":["string","null"]});
        ToolSpec::Function(ResponsesApiTool {
            name: "git_blame".into(),
            description: GIT_BLAME_DESCRIPTION.into(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                ("path".into(), JsonSchema::string(Some(GIT_BLAME_PATH_DESCRIPTION.into()))),
                ("start".into(), JsonSchema { minimum: Some(1.into()), ..JsonSchema::integer(Some(GIT_BLAME_START_DESCRIPTION.into())) }),
                ("end".into(), JsonSchema { minimum: Some(1.into()), ..JsonSchema::integer(Some(GIT_BLAME_END_DESCRIPTION.into())) }),
                ("revision".into(), JsonSchema::string(Some(GIT_BLAME_REVISION_DESCRIPTION.into()))),
                ("source".into(), JsonSchema { enum_values: Some(BlameSource::ALL.map(|source| json!(source)).into()), ..JsonSchema::string(Some(GIT_BLAME_SOURCE_DESCRIPTION.into())) }),
            ]), Some(vec!["path".into(), "start".into(), "end".into()]), Some(false.into())),
            output_schema: Some(crate::tools::context::exact_or_retained_output_schema(json!({"type":"object","additionalProperties":false,"properties":{
                "environment_id":{"type":"string"},"repository_root":nullable_string,"path":{"type":"string"},"revision":{"type":"string"},
                "source":{"type":"string","enum":BlameSource::ALL},
                "commit_oid":nullable_string,"blob_oid":nullable_string,"range":range,
                "range_complete":{"type":"boolean"},"history_complete":{"type":"boolean"},
                "unavailable_reason":nullable_string,
                "groups":{"type":"array","items":{"type":"object","additionalProperties":false,"properties":{
                    "range":range,"attribution":{"type":"string","enum":BlameAttribution::ALL},
                    "commit_oid":nullable_string,"original_path":nullable_string,
                    "original_start":{"type":["integer","null"],"minimum":1},"boundary":{"type":"boolean"}
                },"required":["range","attribution","commit_oid","original_start","original_path","boundary"]}}
            },"required":["environment_id","repository_root","path","revision","source","commit_oid","blob_oid","range","range_complete","history_complete","groups","unavailable_reason"]})).into()),
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let blamed = async move {
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(FunctionCallError::RespondToModel(function_arguments_required("git_blame")));
            };
            let args: Arguments = parse_arguments(arguments)?;
            if args.start == 0 || args.end < args.start || args.end - args.start >= MAX_BLAME_LINES
            {
                return Err(FunctionCallError::RespondToModel(format!(
                    "git_blame requires 1-{MAX_BLAME_LINES} lines in a one-based inclusive range"
                )));
            }
            let (environment, cwd) = prepare_git_read(&invocation, GitRead::Blame).await?;
            let source = args.source.unwrap_or(BlameSource::Revision);
            let result = tokio::select! {
                _ = invocation.cancellation_token.cancelled() => return Err(FunctionCallError::RespondToModel("git_blame cancelled".into())),
                result = codex_git_utils::blame_range(cwd, args.path,
                    args.revision.unwrap_or_else(|| "HEAD".into()), source, args.start, args.end) => result.map_err(FunctionCallError::RespondToModel)?,
            };
            let output = serde_json::to_value(result)
                .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
            git_observation_output(output, &environment.environment_id, &invocation).await
        };
        // Like `git_status`, a read-only Git observation leaves no effects.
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
