use std::time::Duration;

use codex_exec_server::WalkFilters;
use codex_exec_server::WalkOptions;
use codex_file_system::ExecutorFileSystem;
use codex_file_system::FileSystemSandboxContext;
use codex_file_system::WalkStopReason;
use codex_tools::JsonToolOutput;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::wait_for_tool_environment;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

mod fixture;
mod spec;

use fixture::FixtureListing;

pub(crate) struct ListFilesHandler;

const MAX_DEPTH: usize = 64;
const MAX_ENTRIES: usize = 50_000;
const MISSING_PATH_SUGGESTION_TIMEOUT: Duration = Duration::from_millis(50);
const MAX_UNREPRESENTABLE_EXAMPLES: usize = 3;
const MAX_EXAMPLE_URI_BYTES: usize = 512;
// Walk relative to pinned parents. Only a genuine missing component is
// absence; links, inaccessible ancestors and existing non-directories fail.
pub(super) async fn confirmed_missing(path: std::path::PathBuf) -> bool {
    crate::tools::run_blocking_command_analysis(move || {
        codex_file_system::lock_directory_chain(&path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    }).await.unwrap_or(false)
}

fn render_listing_path(cwd: &str, native: String, convention: Option<PathConvention>) -> String {
    let Some(convention) = convention else {
        return native;
    };
    let windows = convention == PathConvention::Windows;
    let normalized_cwd = windows.then(|| cwd.replace('\\', "/"));
    let cwd = normalized_cwd.as_deref().unwrap_or(cwd);
    let normalized = windows.then(|| native.replace('\\', "/"));
    let path = normalized.as_deref().unwrap_or(&native);
    match path.strip_prefix(cwd) {
        Some("") => ".".to_string(),
        Some(rest) if cwd.ends_with('/') => rest.to_string(),
        Some(rest) if rest.starts_with('/') => rest[1..].to_string(),
        _ => native,
    }
}

/// Rendering URI paths into native names and adding tool guidance can change
/// the size. Bound the actual canonical tool JSON, including legacy peers.
fn bounded_listing_json(value: &mut serde_json::Value) -> Result<String, FunctionCallError> {
    let limit = codex_exec_server::MAX_WALK_RESPONSE_BYTES;
    let serialized = value.to_string();
    if serialized.len() <= limit {
        return Ok(serialized);
    }
    drop(serialized);

    let entries = std::mem::take(&mut value["entries"]);
    let errors = std::mem::take(&mut value["errors"]);
    let frontier = std::mem::take(&mut value["unexplored"]);
    let frontier = match frontier {
        serde_json::Value::Array(items) => items,
        _ => Vec::new(),
    };
    // A synthetic root marker is not itself a displaced walk stop.
    let actual_stop = |row: &serde_json::Value| row["reason"] != WalkStopReason::FrontierLimit.as_str();
    let known = frontier.iter().filter(|row| actual_stop(row)).count();
    let frontier_count = value.get("unexplored_omitted")
        .map_or(Some(0), serde_json::Value::as_u64)
        .map(|prior| prior.saturating_add(known as u64));
    value["unexplored_omitted"] = json!(frontier_count);
    value["entries"] = json!([]);
    value["errors"] = json!([]);
    value["complete"] = json!(false);
    value["truncated"] = json!(true);
    if let Some(summary) = value.get_mut("summary") {
        summary["totals_complete"] = json!(false);
    }
    let root = value["path"].clone();
    value["unexplored"] = json!([{
        "path": root,
        "reason": WalkStopReason::ResponseBytes.as_str(),
        "effectiveLimit": limit,
        "partiallyExamined": true,
        "recovery": walk_recovery(Some(WalkStopReason::ResponseBytes), limit, true),
    }]);
    value["recovery_guidance"] = json!("The rendered listing reached its byte limit. Re-list smaller subtrees or narrow the output; cutoffs do not provide a stable cursor.");

    let base_bytes = value.to_string().len();
    let Some(mut remaining) = limit.checked_sub(base_bytes) else {
        return Err(FunctionCallError::RespondToModel(
            "inspect_files/list response envelope exceeds its byte limit".into(),
        ));
    };
    // Alternate between recovery frontiers and errors before packing the
    // ordinary entry prefix. Later small diagnostics can fit when one doesn't.
    let errors = match errors {
        serde_json::Value::Array(items) => items,
        _ => Vec::new(),
    };
    let mut frontier = frontier.into_iter();
    let mut errors = errors.into_iter();
    let mut kept_frontier = 0;
    loop {
        let next_frontier = frontier.next();
        let next_error = errors.next();
        if next_frontier.is_none() && next_error.is_none() {
            break;
        }
        for (key, item) in [("unexplored", next_frontier), ("errors", next_error)] {
            if let Some(item) = item {
                let count_stop = key == "unexplored" && actual_stop(&item);
                if append_listing_row(&mut value[key], item, &mut remaining) && count_stop {
                    kept_frontier += 1_u64;
                }
            }
        }
    }
    value["unexplored_omitted"] = json!(frontier_count.map(|count| count.saturating_sub(kept_frontier)));
    if let serde_json::Value::Array(items) = entries {
        for item in items {
            if !append_listing_row(&mut value["entries"], item, &mut remaining) {
                break;
            }
        }
    }
    Ok(value.to_string())
}

fn append_listing_row(
    array: &mut serde_json::Value,
    item: serde_json::Value,
    remaining: &mut usize,
) -> bool {
    let Some(rows) = array.as_array_mut() else {
        return false;
    };
    let bytes = item.to_string().len() + usize::from(!rows.is_empty());
    let Some(after) = remaining.checked_sub(bytes) else {
        return false;
    };
    *remaining = after;
    rows.push(item);
    true
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum WalkRecovery {
    PartitionScope,
    RetryAfterResolvingGitignoreError,
    StartAtSubtree,
    RetryWithHigherMaxEntries,
    ReduceOutputOrUseAlternateEnumerator,
    UseAlternateEnumerator,
}

fn walk_recovery(
    reason: Option<WalkStopReason>,
    limit: usize,
    partially_examined: bool,
) -> WalkRecovery {
    match (reason, partially_examined) {
        (Some(WalkStopReason::FrontierLimit), _) => WalkRecovery::PartitionScope,
        (Some(WalkStopReason::GitignoreUnavailable), _) => WalkRecovery::RetryAfterResolvingGitignoreError,
        (_, false) => WalkRecovery::StartAtSubtree,
        (Some(WalkStopReason::EntryLimit), true) if limit < MAX_ENTRIES => WalkRecovery::RetryWithHigherMaxEntries,
        (Some(WalkStopReason::ResponseBytes), true) => WalkRecovery::ReduceOutputOrUseAlternateEnumerator,
        _ => WalkRecovery::UseAlternateEnumerator,
    }
}

#[derive(Default, Deserialize, serde::Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum PathStyle {
    #[default]
    CwdRelative,
    RootRelative,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListFilesArgs {
    path: String,
    max_depth: Option<usize>,
    max_entries: Option<usize>,
    max_directories: Option<usize>,
    #[serde(default)]
    path_style: PathStyle,
    include_hidden: Option<bool>,
    include_ignored: Option<bool>,
    include_metadata: Option<bool>,
    summary_only: Option<bool>,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    exclude_directories: Vec<String>,
    #[serde(default)]
    include_paths: Vec<String>,
    #[serde(default)]
    exclude_paths: Vec<String>,
    #[serde(default)]
    exclude_directory_paths: Vec<String>,
}

impl ToolExecutor<ToolInvocation> for ListFilesHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("list_files")
    }

    fn spec(&self) -> ToolSpec {
        spec::create_list_files_tool()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let listed = async move {
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(FunctionCallError::RespondToModel(
                    "inspect_files/list requires function arguments".into(),
                ));
            };
            let args: ListFilesArgs = parse_arguments(arguments)?;
            let max_depth = args.max_depth.unwrap_or(8).min(MAX_DEPTH);
            let max_entries = args.max_entries.unwrap_or(2000).min(MAX_ENTRIES);
            // Unfiltered walks list every traversed directory as an entry. Include
            // patterns list only matching files, so entries do not bound traversal.
            let max_directories = args
                .max_directories
                .unwrap_or(if args.include.is_empty() && args.include_paths.is_empty() {
                    max_entries
                } else {
                    10_000
                })
                .min(10_000);
            let filters = WalkFilters {
                include: args.include,
                exclude: args.exclude,
                exclude_directories: args.exclude_directories,
                include_paths: args.include_paths,
                exclude_paths: args.exclude_paths,
                exclude_directory_paths: args.exclude_directory_paths,
            };
            filters
                .validate()
                .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
            if max_entries == 0 || max_directories == 0 {
                return Err(FunctionCallError::RespondToModel(format!(
                    "inspect_files/list requires max_depth 0-{MAX_DEPTH}, max_entries 1-{MAX_ENTRIES}, and max_directories 1-10000"
                )));
            }
            let fixture = codex_sandboxing::retrieval_fixture();
            let (cwd_uri, path, environment_id, filesystem) = if let Some(fixture) = fixture {
                let scope = fixture.scope(&args.path)
                    .filter(|scope| !fixture.files().contains_key(scope))
                    .ok_or_else(|| FunctionCallError::RespondToModel(
                        "inspect_files/list requires a directory in the retrieval fixture".into(),
                    ))?;
                let root = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path_checked(
                    fixture.root(),
                ).map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
                let filesystem: std::sync::Arc<dyn ExecutorFileSystem> =
                    std::sync::Arc::new(FixtureListing(fixture));
                (PathUri::from_abs_path(&root), PathUri::from_abs_path(&root.join(scope)),
                    "retrieval-fixture".to_string(), filesystem)
            } else {
                let environment = wait_for_tool_environment(
                    &invocation.step_context.environments,
                    &invocation.cancellation_token,
                )
                .await?
                .ok_or_else(|| {
                    FunctionCallError::RespondToModel(
                        "inspect_files/list requires a selected execution environment".into(),
                    )
                })?;
                let path = environment
                    .cwd()
                    .join(&args.path)
                    .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
                (environment.cwd().clone(), path, environment.environment_id.clone(),
                    environment.environment.get_filesystem())
            };
            let sandbox = FileSystemSandboxContext::default();
            let options = WalkOptions {
                max_depth,
                max_directories,
                max_entries,
                follow_directory_symlinks: false,
                summary_only: args.summary_only.unwrap_or(false),
                include_metadata: args.include_metadata.unwrap_or(false),
                prune_hidden_directories: !args.include_hidden.unwrap_or(false),
                // The manifest defines the entire corpus, not a live Git checkout.
                apply_gitignore: fixture.is_none() && !args.include_ignored.unwrap_or(false),
                filters,
            };
            let outcome = tokio::select! {
                biased;
                _ = invocation.cancellation_token.cancelled() => {
                    return Err(FunctionCallError::RespondToModel("inspect_files/list cancelled".into()));
                }
                result = filesystem.walk(&path, options.clone(), Some(&sandbox)) => result,
            };
            let outcome = match outcome {
                Ok(outcome) => outcome,
                Err(error) => {
                    let mut message = format!("unable to list {}: {error}", path.inferred_native_path_string());
                    if fixture.is_none() && error.kind() == std::io::ErrorKind::NotFound
                        && !invocation.cancellation_token.is_cancelled()
                        && invocation.step_context.turn.file_system_sandbox_policy().has_full_disk_read_access()
                        && let (Ok(missing), Ok(cwd)) = (path.to_abs_path(), cwd_uri.to_abs_path())
                    {
                        if filesystem.uses_host_native_paths() && missing.as_path().starts_with(cwd.as_path())
                            && confirmed_missing(missing.as_path().to_owned()).await
                            && !invocation.cancellation_token.is_cancelled()
                        {
                            return Ok(boxed_tool_output(JsonToolOutput::new(json!({
                                "path":path.inferred_native_path_string(), "environment_id":environment_id,
                                "exists":false, "status":codex_protocol::artifact::PathStatus::NotFound, "entries":[], "total_entries":0,
                                "complete":true, "truncated":false, "errors":[],
                            }))));
                        }
                        let suggestions = tokio::select! {
                            biased;
                            _ = invocation.cancellation_token.cancelled() => Vec::new(),
                            result = tokio::time::timeout(
                                MISSING_PATH_SUGGESTION_TIMEOUT,
                                crate::tools::run_blocking_command_analysis(move || {
                                    codex_command_analysis::command_search::nearest_existing_paths(missing.as_path(), cwd.as_path())
                                }),
                            ) => result.ok().and_then(Result::ok).unwrap_or_default(),
                        };
                        if !suggestions.is_empty() {
                            message.push_str("\nPossible existing paths (not verified replacements): ");
                            message.push_str(&suggestions.iter().map(|path| path.display().to_string()).collect::<Vec<_>>().join(", "));
                        }
                    }
                    return Err(FunctionCallError::RespondToModel(message));
                }
            };
            // read_file and list_files take native paths, not URIs. Keep
            // cwd-relative spelling by default; compact mode uses the listing root.
            let cwd = cwd_uri.inferred_native_path_string();
            let convention = cwd_uri.infer_path_convention();
            let root_native = path.inferred_native_path_string();
            let root_convention = path.infer_path_convention();
            let display_path = |uri: &PathUri, native: String| {
                if args.path_style == PathStyle::RootRelative {
                    let relative = render_listing_path(&root_native, native.clone(), root_convention);
                    // A stripped prefix must still name the original entry under
                    // the listing root (e.g. a Windows drive or UNC share).
                    if path.join(&relative).as_ref().is_ok_and(|joined| joined == uri) {
                        relative
                    } else {
                        native
                    }
                } else {
                    render_listing_path(&cwd, native, convention)
                }
            };
            let mut errors = outcome.errors.iter().map(|error| json!({
                "path": display_path(&error.path, error.path.inferred_native_path_string()), "message": error.message,
            })).collect::<Vec<_>>();
            let mut unrepresentable = 0;
            let mut diagnostic_uri_examples = Vec::new();
            let entries = outcome
                .entries
                .iter()
                .filter_map(|entry| {
                    // The filesystem can preserve opaque native identities, but this
                    // tool publishes strings accepted by read_file/list_files. A lossy
                    // replacement label must never name a different healthy sibling.
                    let native = entry.path.infer_path_convention().and_then(|convention| {
                        LegacyAppPathString::from_path_uri(&entry.path, convention)
                            .ok()
                            .filter(|native| {
                                native
                                    .to_path_uri(convention)
                                    .is_ok_and(|roundtrip| roundtrip == entry.path)
                            })
                    });
                    let Some(native) = native else {
                        unrepresentable += 1;
                        let uri = entry.path.as_str();
                        if diagnostic_uri_examples.len() < MAX_UNREPRESENTABLE_EXAMPLES
                            && uri.len() <= MAX_EXAMPLE_URI_BYTES
                        {
                            diagnostic_uri_examples.push(uri);
                        }
                        return None;
                    };
                    let mut value = json!({"path": display_path(&entry.path, native.into_string()), "kind": entry.kind});
                    if options.include_metadata {
                        if let Some(metadata) = &entry.metadata {
                            value["metadata"] = json!(metadata);
                        }
                        if let Some(error) = &entry.metadata_error {
                            value["metadata_error"] = json!(error);
                        }
                    }
                    Some(value)
                })
                .collect::<Vec<_>>();
            if unrepresentable > 0 {
                errors.push(json!({
                    "path": display_path(&path, root_native.clone()),
                    "message": "unrepresentable native entry cannot be addressed losslessly",
                    "count": unrepresentable,
                    "diagnostic_uri_examples": diagnostic_uri_examples,
                }));
            }
            let complete = !outcome.truncated
                && errors.is_empty()
                && outcome.entries.iter().all(|entry| entry.metadata_error.is_none());
            let mut value = json!({
                "path": root_native,
                "environment_id": environment_id,
                "effective_walk_options": {
                    "max_depth": options.max_depth,
                    "max_entries": options.max_entries,
                    "max_directories": options.max_directories,
                    "follow_directory_symlinks": options.follow_directory_symlinks,
                    "include_metadata": options.include_metadata,
                    "summary_only": options.summary_only,
                    "prune_hidden_directories": options.prune_hidden_directories,
                    "filters": options.filters,
                    "max_response_bytes": codex_exec_server::MAX_WALK_RESPONSE_BYTES,
                    "apply_gitignore": options.apply_gitignore,
                },
                "limits_clamped": args.max_depth.is_some_and(|value| value > MAX_DEPTH)
                    || args.max_entries.is_some_and(|value| value > MAX_ENTRIES)
                    || args.max_directories.is_some_and(|value| value > 10_000),
                "entries": entries,
                "errors": errors,
                "truncated": outcome.truncated,
                "unexplored": outcome.unexplored.iter().map(|stop| json!({
                    "path": display_path(&stop.path, stop.path.inferred_native_path_string()), "reason": stop.reason,
                    "effectiveLimit": stop.effective_limit, "partiallyExamined": stop.partially_examined,
                    "recovery": walk_recovery(stop.known_reason(), stop.effective_limit, stop.partially_examined),
                })).collect::<Vec<_>>(),
                "continuation_policy": "Cutoffs are re-examination scopes, not stable pages. A partially examined directory has no offset.",
                "complete": complete,
            });
            if outcome.unexplored_omitted.is_some_and(|n| n > 0)
                || (outcome.unexplored_omitted.is_none() && outcome.truncated)
            {
                value["unexplored_omitted"] = json!(outcome.unexplored_omitted);
            }
            if args.path_style == PathStyle::RootRelative {
                value["path_style"] = json!("root_relative");
            }
            if outcome.truncated {
                value["recovery_guidance"] = json!("Re-list unexamined subtrees separately; rebase root-relative filters. For a partially examined directory, raising a soft entry limit may help; retrying at a hard cap can repeat the same prefix. If bounds still prevent coverage, use an authorized streaming enumerator in the same environment (e.g. PowerShell Get-ChildItem -LiteralPath with -Force and no -Recurse, or find -maxdepth 1 -print0 where supported), then walk smaller subtrees. Preserve access rules and account for differences in hidden, ignore and symlink handling.");
            }
            if let Some(summary) = &outcome.summary {
                value["summary"] = json!({
                    "files": summary.files,
                    "directories": summary.directories,
                    "file_bytes": summary.file_bytes,
                    "entries_examined": summary.entries_examined,
                    "directories_read": summary.directories_read,
                    "skipped": summary.skipped,
                    "totals_complete": complete,
                    "scope": "Eligible descendants under effective_walk_options, excluding the root and skipped entries/subtrees; logical file bytes counted per path, not allocated storage or unique objects.",
                    "symlink_policy": "Directory links are omitted and never followed; file links count link sizes per path without probing targets.",
                });
            } else if outcome.gitignored_entries > 0 {
                // Summaries already report this as summary.skipped.gitignored.
                value["gitignored_omitted"] = json!(outcome.gitignored_entries);
            }
            let serialized = bounded_listing_json(&mut value)?;
            let evidence = crate::tools::context::semantic_evidence_sampling_signal(json!({
                "source": "list_files",
                "scope": {"path": value["path"], "environment_id": value["environment_id"],
                    "walk_options": value["effective_walk_options"]},
                "identity": crate::tool_history::sha256(serialized.as_bytes()),
            }));
            Ok(boxed_tool_output(
                JsonToolOutput::new(value).with_sampling_request_signal(evidence),
            ))
        };
        // Settle walk and argument errors alike; this owner only reads the filesystem.
        Box::pin(async move {
            listed
                .await
                .map_err(super::read_tool_output::settled_recovery_failure)
        })
    }
}

impl CoreToolRuntime for ListFilesHandler {
    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }

    fn permits_shared_workspace_observation(&self, _payload: &ToolPayload) -> bool {
        true
    }
}

