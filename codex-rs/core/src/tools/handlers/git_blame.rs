//! The git_blame tool: attribution of one line range, and the history of a batch of ranges.

use std::collections::BTreeMap;

use codex_git_utils::BlameAttribution;
use codex_git_utils::BlameSource;
use codex_git_utils::DEFAULT_HISTORY_PATCH_BYTES;
use codex_git_utils::HistoryRange;
use codex_git_utils::LineHistoryRequest;
use codex_git_utils::LineHistoryStatus;
use codex_git_utils::MAX_BLAME_LINES;
use codex_git_utils::MAX_HISTORY_RANGES;
use codex_git_utils::MAX_PATCH_BYTES;
use codex_git_utils::SegmentKind;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde_json::Value;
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
    "To check why lines exist before removing or weakening them, pass every {path,start,end} of the edit in ranges. ",
    "Each row then answers separately: the commits that touched the range (newest first: hash, date, subject, hunks), following renames and text moved or split from another file. ",
    "Its lines count in the working tree by default. segments say which lines are unchanged, edited, added, removed or moved_or_copied. ",
    "New files, uncommitted lines and bad ranges are answers (status), not failures. ",
    "For ranges, history_complete excludes shallow history, unanswered rows, incomplete move searches and omitted commits. ",
    "Move matching is heuristic; hunk text has a separate byte budget. ",
    "Without ranges: secondary Git attribution for one repository-root-relative regular UTF-8 file and a one-based inclusive line range (maximum 200 lines; file limit 8 MiB). ",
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
const GIT_BLAME_RANGE_END_DESCRIPTION: &str = "Last line, inclusive.";
const GIT_BLAME_REVISION_DESCRIPTION: &str =
    "Commit revision resolved once; default HEAD, including the working-tree baseline.";
const GIT_BLAME_SOURCE_DESCRIPTION: &str =
    "Default revision, or working_tree with ranges; working_tree reads captured uncommitted bytes.";
const GIT_BLAME_RANGES_DESCRIPTION: &str =
    "1-64 line ranges whose commit history to return; replaces path, start and end.";
const GIT_BLAME_PATCH_BYTES_DESCRIPTION: &str =
    "With ranges only: hunk bytes shared by all rows; default 16384, at most 131072. Hunks that do not fit are left out whole; hunk_bytes keeps their size.";
const RANGES_OR_ONE_RANGE: &str =
    "git_blame takes either ranges, optionally with max_patch_bytes, or one path with start and end";
const _: () = assert!(MAX_HISTORY_RANGES == 64 && DEFAULT_HISTORY_PATCH_BYTES == 16384 && MAX_PATCH_BYTES == 131072);

pub(crate) struct GitBlameHandler;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    path: Option<String>,
    start: Option<usize>,
    end: Option<usize>,
    ranges: Option<Vec<HistoryRange>>,
    max_patch_bytes: Option<usize>,
    revision: Option<String>,
    source: Option<BlameSource>,
}

/// The two questions the tool answers.
enum Question {
    Attribution { path: String, start: usize, end: usize },
    History { ranges: Vec<HistoryRange>, max_patch_bytes: usize },
}

impl Arguments {
    fn question(&mut self) -> Result<Question, FunctionCallError> {
        match (self.path.take(), self.start, self.end, self.ranges.take(), self.max_patch_bytes) {
            (None, None, None, Some(ranges), budget) => Ok(Question::History {
                ranges,
                max_patch_bytes: budget.unwrap_or(DEFAULT_HISTORY_PATCH_BYTES).min(MAX_PATCH_BYTES),
            }),
            (Some(path), Some(start), Some(end), None, None) => {
                if start == 0 || end < start || end - start >= MAX_BLAME_LINES {
                    return Err(FunctionCallError::RespondToModel(format!(
                        "git_blame requires 1-{MAX_BLAME_LINES} lines in a one-based inclusive range"
                    )));
                }
                Ok(Question::Attribution { path, start, end })
            }
            _ => Err(FunctionCallError::RespondToModel(RANGES_OR_ONE_RANGE.into())),
        }
    }
}

fn history_schema() -> Value {
    let range = json!({"type":"object","additionalProperties":false,
        "properties":{"start":{"type":"integer"},"end":{"type":"integer"}},"required":["start","end"]});
    let nullable_string = json!({"type":["string","null"]});
    json!({"type":"object","additionalProperties":false,"properties":{
        "environment_id":{"type":"string"},"repository_root":nullable_string,"revision":{"type":"string"},
        "source":{"type":"string","enum":BlameSource::ALL},"commit_oid":nullable_string,
        "shallow":{"type":"boolean"},"history_complete":{"type":"boolean"},"unavailable_reason":nullable_string,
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
    },"required":["environment_id","repository_root","revision","source","commit_oid","shallow","history_complete","rows","unavailable_reason"]})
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
                ("ranges".into(), JsonSchema { min_items: Some(1), max_items: Some(MAX_HISTORY_RANGES as u64), ..JsonSchema::array(JsonSchema::object(BTreeMap::from([
                    ("path".into(), JsonSchema::string(Some(GIT_BLAME_PATH_DESCRIPTION.into()))),
                    ("start".into(), JsonSchema::integer(Some(GIT_BLAME_START_DESCRIPTION.into()))),
                    ("end".into(), JsonSchema::integer(Some(GIT_BLAME_RANGE_END_DESCRIPTION.into()))),
                ]), Some(vec!["path".into(), "start".into(), "end".into()]), Some(false.into())), Some(GIT_BLAME_RANGES_DESCRIPTION.into())) }),
                ("max_patch_bytes".into(), JsonSchema { minimum: Some(0.into()), ..JsonSchema::integer(Some(GIT_BLAME_PATCH_BYTES_DESCRIPTION.into())) }),
                ("path".into(), JsonSchema::string(Some(GIT_BLAME_PATH_DESCRIPTION.into()))),
                ("start".into(), JsonSchema { minimum: Some(1.into()), ..JsonSchema::integer(Some(GIT_BLAME_START_DESCRIPTION.into())) }),
                ("end".into(), JsonSchema { minimum: Some(1.into()), ..JsonSchema::integer(Some(GIT_BLAME_END_DESCRIPTION.into())) }),
                ("revision".into(), JsonSchema::string(Some(GIT_BLAME_REVISION_DESCRIPTION.into()))),
                ("source".into(), JsonSchema { enum_values: Some(BlameSource::ALL.map(|source| json!(source)).into()), ..JsonSchema::string(Some(GIT_BLAME_SOURCE_DESCRIPTION.into())) }),
            ]), None, Some(false.into())),
            output_schema: Some(crate::tools::context::exact_or_retained_output_schema(json!({"anyOf":[history_schema(),{"type":"object","additionalProperties":false,"properties":{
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
            },"required":["environment_id","repository_root","path","revision","source","commit_oid","blob_oid","range","range_complete","history_complete","groups","unavailable_reason"]}]})).into()),
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let blamed = async move {
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(FunctionCallError::RespondToModel(function_arguments_required("git_blame")));
            };
            let mut args: Arguments = parse_arguments(arguments)?;
            let question = args.question()?;
            let revision = args.revision.unwrap_or_else(|| "HEAD".into());
            let (environment, cwd) = prepare_git_read(&invocation, GitRead::Blame).await?;
            let answer = async {
                match question {
                    Question::Attribution { path, start, end } => {
                        let source = args.source.unwrap_or(BlameSource::Revision);
                        codex_git_utils::blame_range(cwd, path, revision, source, start, end)
                            .await
                            .map(serde_json::to_value)
                    }
                    Question::History { ranges, max_patch_bytes } => {
                        let source = args.source.unwrap_or(BlameSource::WorkingTree);
                        codex_git_utils::line_history(cwd, LineHistoryRequest { ranges, revision, source, max_patch_bytes })
                            .await
                            .map(serde_json::to_value)
                    }
                }
            };
            let output = tokio::select! {
                _ = invocation.cancellation_token.cancelled() => return Err(FunctionCallError::RespondToModel("git_blame cancelled".into())),
                result = answer => result.map_err(FunctionCallError::RespondToModel)?,
            }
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
