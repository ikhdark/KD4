use std::collections::BTreeMap;

use codex_git_utils::MAX_INSPECTION_ENTRIES;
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

const GIT_STATUS_DESCRIPTION: &str = concat!(
    "Inspect Git's machine-readable NUL-delimited porcelain status with separate staged (HEAD to index), unstaged (index to working tree), untracked and conflicted views. ",
    "Files with both staged and unstaged edits belong to both views, retaining both exact X/Y status columns (space means unchanged). ",
    "Use compact_files to store each displayed record once. ",
    "path is the current/destination repository-root-relative path; original_path preserves the rename/copy source, never a parsed arrow string. ",
    "Conflicts appear only in conflicted, not as staged resolutions. ",
    "total_files counts unique status records; view totals overlap and remain complete when their file lists are truncated. ",
    "Untracked directories are expanded to individual files; ignored files are excluded. ",
    "Status paths limit changed-file selection, not a tracked-path existence check. ",
    "Mutable observations are not coherent snapshots. ",
    "Submodules report checked-out commit changes, not dirty nested working trees. ",
    "Uses a private index copy, disables configured clean/process filters, hooks and fsmonitor, and never refreshes or locks the caller's index. ",
    "Where suppressed conversion matters, the worktree column can differ from ordinary Git status; see warnings. ",
    "No fetching or repository writes. ",
    "Local full-disk-read environments only; failures, non-UTF-8 paths, timeouts and capture above 8 MiB fail explicitly, never as a clean view. ",
    "Opt in with wait_ms/baseline for deduplicated working-tree/index/ref notifications and with include_ownership for advisory operation/agent lineage. ",
    "Add ownership_only for bounded displayed-path hints without a baseline; events alone prove no change and hints authorize no overwrite. ",
    "Use inspect_git/diff for patch contents of one comparison. ",
    "No source-read credit.",
);
const GIT_STATUS_WAIT_MS_DESCRIPTION: &str =
    "Opt in to working-tree notifications: 0 captures a baseline; 1..300000 subscribes to relevant paths plus index/refs BEFORE baseline capture, then rechecks authoritative Git/content state. Duplicate events are ignored. Event overflow is rechecked against that state; lost or degraded coverage returns rescan_required, never proof of a change. Wait budget starts after capture; Git reads retain their own bounded deadlines. No atomic snapshot. Raw capture is bounded to 10000 selected files, 8 MiB/file and 64 MiB total. Refusal means no baseline or wait result for the requested selection.";
const GIT_STATUS_BASELINE_DESCRIPTION: &str =
    "Optional previous state_sha256 for the same repository/path selection. Compared immediately after subscription; detects changes between calls. Requires wait_ms or include_ownership. Omit to wait for a change from a newly captured baseline.";
const GIT_STATUS_INCLUDE_OWNERSHIP_DESCRIPTION: &str =
    "Include process-local advisory producing-operation/agent hints for displayed changed paths, preserving overlapping patch lineage. By default this also returns the established whole-scope state_sha256, even without waiting. Unrecorded/ambiguous changes are unknown. Hints are not locks, exclusive ownership or authority to overwrite; a byte match is not exclusive attribution.";
const GIT_STATUS_OWNERSHIP_ONLY_DESCRIPTION: &str =
    "Requires include_ownership and no wait_ms or baseline. Hash only regular displayed files (including rename/copy sources), with 8 MiB/file and 64 MiB total limits. Directories, symlinks, path aliases, Git links and paths through unvalidated parents are omitted from hints. If optional capture fails, valid status still returns; warnings note unavailable hints. Returns no state_sha256 or wait flags: omitted paths are not observed for state identity. Omit this option or use wait_ms:0 to capture a reusable whole-scope baseline.";
const GIT_STATUS_OWNERSHIP_BEFORE_SEQUENCE_DESCRIPTION: &str =
    "Previous ownership_hints.next_before_sequence with the same paths and include_ownership for older retained lineage. Fresh observations may differ; a cursor does not pin provenance.";
const GIT_STATUS_PATHS_DESCRIPTION: &str =
    "Literal, case-sensitive repository-root-relative file/directory paths; omitted means the whole repository.";
const GIT_STATUS_MAX_FILES_DESCRIPTION: &str =
    "Maximum file records per view; default 50. Totals cover all selected changes.";
const GIT_STATUS_COMPACT_FILES_DESCRIPTION: &str =
    "Default false. Return each displayed record once in top-level files; each view's files are zero-based indices into it, in unchanged view order. View totals and truncation are unchanged. False returns full records in each view.";

const STATUS_INVENTORY_CAPPED: &str =
    "The full file lists exceed the native per-view record cap. For a fresh inventory, stream the same selection's NUL-delimited porcelain v1 status in an authorized read-only Git workflow with the same rename, ignore, untracked and submodule rules, a private index, and filters, hooks and fsmonitor disabled. It cannot complete the earlier mutable observation.";
const STATUS_ENRICHED_INVENTORY_CAPPED: &str =
    "The full file lists exceed the native per-view record cap. Plain Git status does not supply the requested baseline, notifications or ownership hints. The returned lists remain incomplete.";

pub(crate) struct GitStatusHandler;

const MAX_WAIT_MS: u64 = 300_000;
const STATUS_VIEWS: [&str; 4] = ["staged", "unstaged", "untracked", "conflicted"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    #[serde(default)]
    paths: Vec<String>,
    max_files: Option<usize>,
    #[serde(default)]
    compact_files: bool,
    wait_ms: Option<u64>,
    baseline: Option<String>,
    #[serde(default)]
    include_ownership: bool,
    #[serde(default)]
    ownership_only: bool,
    ownership_before_sequence: Option<u64>,
}

impl ToolExecutor<ToolInvocation> for GitStatusHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("git_status")
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        let string = json!({"type":"string"});
        let entry = json!({"type":"object","additionalProperties":false,"properties":{
            "path":string,"original_path":{"type":["string","null"]},
            "index_status":string,"worktree_status":string},
            "required":["path","original_path","index_status","worktree_status"]});
        let view = json!({"type":"object","additionalProperties":false,"properties":{
            "total_files":{"type":"integer","minimum":0},"files":{"anyOf":[
                {"type":"array","items":entry},{"type":"array","items":{"type":"integer","minimum":0}}
            ]},
            "truncated":{"type":"boolean"}},"required":["total_files","files","truncated"]});
        ToolSpec::Function(ResponsesApiTool {
            name: "git_status".into(),
            description: GIT_STATUS_DESCRIPTION.into(),
            strict: false, defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                ("wait_ms".into(), JsonSchema { minimum: Some(0.into()), maximum: Some(MAX_WAIT_MS.into()), ..JsonSchema::integer(Some(GIT_STATUS_WAIT_MS_DESCRIPTION.into())) }),
                ("baseline".into(), JsonSchema::string(Some(GIT_STATUS_BASELINE_DESCRIPTION.into()))),
                ("include_ownership".into(), JsonSchema::boolean(Some(GIT_STATUS_INCLUDE_OWNERSHIP_DESCRIPTION.into()))),
                ("ownership_only".into(), JsonSchema::boolean(Some(GIT_STATUS_OWNERSHIP_ONLY_DESCRIPTION.into()))),
                ("ownership_before_sequence".into(), JsonSchema { minimum: Some(1.into()), ..JsonSchema::integer(Some(GIT_STATUS_OWNERSHIP_BEFORE_SEQUENCE_DESCRIPTION.into())) }),
                ("paths".into(), JsonSchema { max_items: Some(64), ..JsonSchema::array(JsonSchema::string(None), Some(GIT_STATUS_PATHS_DESCRIPTION.into())) }),
                ("max_files".into(), JsonSchema { minimum: Some(1.into()), maximum: Some(1000.into()), ..JsonSchema::integer(Some(GIT_STATUS_MAX_FILES_DESCRIPTION.into())) }),
                ("compact_files".into(), JsonSchema::boolean(Some(GIT_STATUS_COMPACT_FILES_DESCRIPTION.into()))),
            ]), Some(vec![]), Some(false.into())),
            output_schema: Some(crate::tools::context::exact_or_retained_output_schema(json!({"type":"object","additionalProperties":false,"properties":{
                "environment_id":string,"repository_root":string,"paths":{"type":"array","items":string},
                "total_files":{"type":"integer","minimum":0},"files":{"type":"array","items":entry},
                "staged":view,"unstaged":view,
                "untracked":view,"conflicted":view,"coherent_snapshot_verified":{"type":"boolean"},"warnings":string,
                "state_sha256":string,"change_detected":{"type":"boolean"},"rescan_required":{"type":"boolean"},"timed_out":{"type":"boolean"},
                "capture_limit_guidance":{"type":"string"},
                "ownership_hints":{"type":"object","additionalProperties":true}},
                "required":["environment_id","repository_root","paths","total_files","staged","unstaged","untracked","conflicted","coherent_snapshot_verified","warnings"]})).into()),
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let observed = async move {
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(FunctionCallError::RespondToModel(function_arguments_required("git_status")));
            };
            let args: Arguments = parse_arguments(arguments)?;
            if args.wait_ms.is_some_and(|wait| wait > MAX_WAIT_MS)
                || (args.baseline.is_some() && args.wait_ms.is_none() && !args.include_ownership)
            {
                return Err(FunctionCallError::RespondToModel("wait_ms must be 0..300000; baseline requires wait_ms or include_ownership".into()));
            }
            if args.ownership_only
                && (!args.include_ownership || args.wait_ms.is_some() || args.baseline.is_some())
            {
                return Err(FunctionCallError::RespondToModel(
                    "ownership_only requires include_ownership and cannot be combined with wait_ms or baseline".into(),
                ));
            }
            if args.ownership_before_sequence.is_some() && !args.include_ownership {
                return Err(FunctionCallError::RespondToModel("ownership_before_sequence requires include_ownership".into()));
            }
            let (environment, cwd) = prepare_git_read(&invocation, GitRead::Status).await?;
            let max_files = args.max_files.unwrap_or(50);
            let mut result = tokio::select! {
                _ = invocation.cancellation_token.cancelled() => return Err(FunctionCallError::RespondToModel(git_read_cancelled("git_status"))),
                result = async {
                    if args.ownership_only {
                        let (status, files) = codex_git_utils::inspect_status_with_ownership_candidates(cwd, args.paths, max_files).await?;
                        let files = files.into_iter().map(|file| (file.path, file.sha256)).collect::<Vec<_>>();
                        let mut value = serde_json::to_value(status).map_err(|error| error.to_string())?;
                        value["ownership_hints"] = codex_apply_patch::compact_change_ownership_hints(&files, args.ownership_before_sequence);
                        Ok::<_, String>(value)
                    } else if args.wait_ms.is_some() || args.include_ownership {
                        let observed = codex_git_utils::observe_working_tree(cwd, args.paths, max_files, args.baseline,
                            std::time::Duration::from_millis(args.wait_ms.unwrap_or(0))).await?;
                        let mut value = serde_json::to_value(&observed).map_err(|error| error.to_string())?;
                        if args.include_ownership {
                            value["ownership_hints"] = codex_apply_patch::compact_change_ownership_hints(&observed.ownership_files(), args.ownership_before_sequence);
                        }
                        Ok(value)
                    } else {
                        serde_json::to_value(codex_git_utils::inspect_status(cwd, args.paths, max_files).await?)
                            .map_err(|error| error.to_string())
                    }
                } => result.map_err(FunctionCallError::RespondToModel)?,
            };
            if STATUS_VIEWS.into_iter().any(|view| result[view]["truncated"] == true) {
                let required = STATUS_VIEWS.into_iter()
                    .filter_map(|view| result[view]["total_files"].as_u64())
                    .max();
                let retry = native_limit_retry("max_files", max_files, MAX_INSPECTION_ENTRIES, required);
                result["capture_limit_guidance"] = json!(retry.unwrap_or_else(|| {
                    if args.wait_ms.is_none() && !args.include_ownership {
                        STATUS_INVENTORY_CAPPED.into()
                    } else {
                        STATUS_ENRICHED_INVENTORY_CAPPED.into()
                    }
                }));
            }
            if args.compact_files {
                compact_status_files(&mut result);
            }
            git_observation_output(result, &environment.environment_id, &invocation).await
        };
        // Git reads use a private index copy and request no repository writes;
        // a legacy failure leaves no effects to recover.
        Box::pin(async move {
            observed
                .await
                .map_err(super::read_tool_output::settled_recovery_failure)
        })
    }
}

/// Keep each view's exact order and bounded membership while sharing records.
fn compact_status_files(value: &mut serde_json::Value) {
    let mut files = Vec::new();
    let mut indices = BTreeMap::new();
    for name in STATUS_VIEWS {
        if let Some(entries) = value[name]["files"].as_array_mut() {
            for entry in entries {
                let status = std::mem::take(entry);
                let key = ["path", "original_path", "index_status", "worktree_status"]
                    .map(|field| status[field].as_str().map(str::to_owned));
                let index = *indices.entry(key).or_insert_with(|| {
                    let index = files.len();
                    files.push(status);
                    index
                });
                *entry = json!(index);
            }
        }
    }
    value["files"] = json!(files);
}

impl CoreToolRuntime for GitStatusHandler {
    fn waits_for_workspace_changes(&self, payload: &ToolPayload) -> bool {
        let ToolPayload::Function { arguments } = payload else { return false; };
        serde_json::from_str::<Arguments>(arguments).ok()
            .is_some_and(|args| args.wait_ms.is_some_and(|wait| (1..=MAX_WAIT_MS).contains(&wait)))
    }

    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }
}
