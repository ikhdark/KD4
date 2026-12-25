use std::collections::BTreeMap;

use codex_git_utils::ConflictMarkerKind;
use codex_git_utils::ConflictMarkerScanStatus;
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
use crate::tools::handlers::git_inspection::native_limit_retry;
use crate::tools::handlers::git_inspection::git_read_cancelled;
use crate::tools::handlers::git_inspection::prepare_git_read;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::function_arguments_required;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

const GIT_CONFLICTS_DESCRIPTION: &str =
    "Inventory conflicts from Git's NUL-delimited unmerged index entries, grouped by repository-root-relative path with exact mode/OID and stages (1 base, 2 ours, 3 theirs). Absent stages remain absent, including delete/modify and add/add conflicts. Every returned path is unmerged even when markers are absent: binary files, deleted files and manually edited worktrees may have none. Optional worktree marker hints give 1-based lines and start/base/separator/end kinds, respecting conflict-marker-size (default 7), CRLF and diff3/zdiff3 delimiters. Delimiter-shaped text is a candidate, not proof of an active marker block. NUL-containing data is reported as binary; symlinks/special files are not intentionally followed. Scans are bounded to 8 MiB per returned file and 32 MiB total, with explicit byte/budget/read failures. At most 1000 marker locations are returned across all files; markers_omitted counts detected locations excluded by either marker limit, not markers in unscanned bytes. A shared marker_size_error describes an unavailable attribute read. total_files covers all selected index conflicts even when files is truncated. Missing markers NEVER imply resolution. Mutable index/worktree observations are not a coherent snapshot. Read-only: never resolves, stages, refreshes or locks the index; no filters, hooks, fetches or repository writes. Local full-disk-read environments only. Index errors, non-UTF-8 paths, timeout and Git capture above 8 MiB fail explicitly, never as no conflicts. No source-read credit. An oversized direct result retains the exact returned observation, not files or markers outside the capture limits.";
const GIT_CONFLICTS_PATHS_DESCRIPTION: &str =
    "Literal case-sensitive repository-root-relative files/directories; omitted means all conflicts.";
const GIT_CONFLICTS_MAX_FILES_DESCRIPTION: &str =
    "Maximum returned conflicted paths; default 50. Total remains complete.";
const GIT_CONFLICTS_MAX_MARKERS_DESCRIPTION: &str =
    "Maximum marker locations per returned file; default 20. At most 1000 locations are returned across the response.";

fn conflicted_paths_capped(retry: impl std::fmt::Display) -> String {
    format!("Conflicted paths cap at 1000.{retry} If the native limit is insufficient, partition by nonoverlapping literal paths, or discover the complete index inventory with an authorized read-only Git ls-files --unmerged -z -- operation. A fresh observation can differ from this one.")
}

fn marker_locations_capped(retry: impl std::fmt::Display) -> String {
    format!("Marker locations are bounded per file and to 1000 across the response.{retry} If the native limit is insufficient, narrow the literal path selection or use read_file line ranges on the worktree file; marker lines are advisory, and index stages remain authoritative.")
}

pub(crate) struct GitConflictsHandler;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    #[serde(default)]
    paths: Vec<String>,
    max_files: Option<usize>,
    max_markers: Option<usize>,
}

impl ToolExecutor<ToolInvocation> for GitConflictsHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("git_conflicts")
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        let string = json!({"type":"string"});
        let integer = json!({"type":"integer","minimum":0});
        let stage = json!({"type":"object","additionalProperties":false,"properties":{
            "stage":{"type":"integer","enum":[1,2,3]},"mode":string,"oid":string},"required":["stage","mode","oid"]});
        let marker = json!({"type":"object","additionalProperties":false,"properties":{
            "line":{"type":"integer","minimum":1},"kind":{"type":"string","enum":ConflictMarkerKind::ALL}},"required":["line","kind"]});
        let scan = json!({"type":"object","additionalProperties":false,"properties":{
            "status":{"type":"string","enum":ConflictMarkerScanStatus::ALL},
            "marker_size":{"type":"integer","minimum":1},"bytes_scanned":integer,"markers":{"type":"array","items":marker},
            "markers_truncated":{"type":"boolean"},"markers_omitted":integer,"error":{"type":["string","null"]}},
            "required":["status","marker_size","bytes_scanned","markers","markers_truncated","error"]});
        let file = json!({"type":"object","additionalProperties":false,"properties":{
            "path":string,"stages":{"type":"array","items":stage},"marker_scan":scan},"required":["path","stages","marker_scan"]});
        ToolSpec::Function(ResponsesApiTool {
            name: "git_conflicts".into(),
            description: GIT_CONFLICTS_DESCRIPTION.into(),
            strict: false, defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                ("paths".into(), JsonSchema { max_items: Some(64), ..JsonSchema::array(JsonSchema::string(None), Some(GIT_CONFLICTS_PATHS_DESCRIPTION.into())) }),
                ("max_files".into(), JsonSchema { minimum: Some(1.into()), maximum: Some(1000.into()), ..JsonSchema::integer(Some(GIT_CONFLICTS_MAX_FILES_DESCRIPTION.into())) }),
                ("max_markers".into(), JsonSchema { minimum: Some(1.into()), maximum: Some(1000.into()), ..JsonSchema::integer(Some(GIT_CONFLICTS_MAX_MARKERS_DESCRIPTION.into())) }),
            ]), Some(vec![]), Some(false.into())),
            output_schema: Some(crate::tools::context::exact_or_retained_output_schema(json!({"type":"object","additionalProperties":false,"properties":{
                "environment_id":string,"repository_root":string,"paths":{"type":"array","items":string},
                "total_files":integer,"files":{"type":"array","items":file},"truncated":{"type":"boolean"},
                "coherent_snapshot_verified":{"type":"boolean"},"warnings":string,"marker_size_error":string,
                "capture_limit_guidance":{"type":"array","items":string}},
                "required":["environment_id","repository_root","paths","total_files","files","truncated","coherent_snapshot_verified","warnings"]})).into()),
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let inspected = async move {
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(FunctionCallError::RespondToModel(function_arguments_required("git_conflicts")));
            };
            let args: Arguments = parse_arguments(arguments)?;
            let (environment, cwd) = prepare_git_read(&invocation, GitRead::Conflicts).await?;
            let max_files = args.max_files.unwrap_or(50);
            let max_markers = args.max_markers.unwrap_or(20);
            let result = tokio::select! {
                _ = invocation.cancellation_token.cancelled() => return Err(FunctionCallError::RespondToModel(git_read_cancelled("git_conflicts"))),
                result = codex_git_utils::inspect_conflicts(cwd, args.paths, max_files, max_markers) => result.map_err(FunctionCallError::RespondToModel)?,
            };
            let mut guidance = Vec::new();
            if result.truncated {
                let retry = native_limit_retry("max_files", max_files, 1000);
                guidance.push(conflicted_paths_capped(&retry));
            }
            if result.files.iter().any(|file| file.marker_scan.markers_truncated) {
                let returned = result.files.iter().map(|file| file.marker_scan.markers.len()).sum::<usize>();
                let retry = if returned < 1000 {
                    native_limit_retry("max_markers", max_markers, 1000)
                } else {
                    String::new()
                };
                guidance.push(marker_locations_capped(&retry));
            }
            let mut output = serde_json::to_value(result)
                .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
            if !guidance.is_empty() {
                output["capture_limit_guidance"] = json!(guidance);
            }
            git_observation_output(output, &environment.environment_id, &invocation).await
        };
        // Like `git_status`, a read-only Git observation leaves no effects.
        Box::pin(async move {
            inspected
                .await
                .map_err(super::read_tool_output::settled_recovery_failure)
        })
    }
}

impl CoreToolRuntime for GitConflictsHandler {
    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }
}
