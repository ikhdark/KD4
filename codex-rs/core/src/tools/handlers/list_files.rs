//! The list_files tool: arguments, the walk, the listing packet.

use codex_exec_server::WalkFilters;
use codex_exec_server::WalkOptions;
use codex_file_system::ExecutorFileSystem;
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
mod linked_root;
mod response_bound;
mod spec;

use fixture::FixtureListing;
use linked_root::LinkedRoot;
use crate::tools::handlers::missing_path::absence_is_settled;
use crate::tools::handlers::missing_path::nearest_existing_paths;
use crate::tools::handlers::missing_path::suggestion_note;
use crate::tools::handlers::function_arguments_required;
use crate::tools::handlers::selected_environment_required;
use response_bound::WalkRecovery;
use response_bound::bounded_listing_json;
use response_bound::walk_recovery;

const LISTING_SUMMARY_SCOPE: &str =
    "Eligible descendants under effective_walk_options, excluding the root and skipped entries/subtrees; logical file bytes counted per path, not allocated storage or unique objects.";
const LISTING_LINK_POLICY: &str =
    "Directory links are omitted and never followed; file links count link sizes per path without probing targets.";

pub(crate) struct ListFilesHandler;

const MAX_DEPTH: usize = 64;
const MAX_ENTRIES: usize = 50_000;
const MAX_UNREPRESENTABLE_EXAMPLES: usize = 3;
const MAX_EXAMPLE_URI_BYTES: usize = 512;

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
                return Err(FunctionCallError::RespondToModel(function_arguments_required("inspect_files/list")));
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
            let (cwd_uri, mut path, environment_id, filesystem) = if let Some(fixture) = fixture {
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
                    FunctionCallError::RespondToModel(selected_environment_required("inspect_files/list"))
                })?;
                let path = environment
                    .cwd()
                    .join(&args.path)
                    .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
                (environment.cwd().clone(), path, environment.environment_id.clone(),
                    environment.environment.get_filesystem())
            };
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
            // The walk refuses a root behind a directory link. A link that stays
            // in the workspace names an ordinary directory of it, so list that
            // directory by its real path, under the same no-follow walk.
            let mut linked_root = None;
            let walk = async {
                let refused = match filesystem.walk(&path, options.clone()).await {
                    Err(error) if fixture.is_none() && error.kind() != std::io::ErrorKind::NotFound => error,
                    outcome => return outcome,
                };
                linked_root = LinkedRoot::resolve(filesystem.as_ref(), &path, &cwd_uri).await;
                match &linked_root {
                    Some(linked) if linked.inside_workspace => {
                        filesystem.walk(&linked.target, options.clone()).await
                    }
                    _ => Err(refused),
                }
            };
            let outcome = tokio::select! {
                biased;
                _ = invocation.cancellation_token.cancelled() => {
                    return Err(FunctionCallError::RespondToModel("inspect_files/list cancelled".into()));
                }
                result = walk => result,
            };
            match &linked_root {
                Some(linked) if linked.inside_workspace => path = linked.target.clone(),
                Some(linked) => {
                    return Ok(boxed_tool_output(JsonToolOutput::new(linked.not_followed(&environment_id))));
                }
                None => {}
            }
            let outcome = match outcome {
                Ok(outcome) => outcome,
                Err(error) => {
                    let mut message = format!("unable to list {}: {error}", path.inferred_native_path_string());
                    if fixture.is_none() && error.kind() == std::io::ErrorKind::NotFound
                        && !invocation.cancellation_token.is_cancelled()
                        && invocation.step_context.turn.file_system_sandbox_policy().has_full_disk_read_access()
                        && let (Ok(missing), Ok(cwd)) = (path.to_abs_path(), cwd_uri.to_abs_path())
                    {
                        if filesystem.uses_host_native_paths()
                            && absence_is_settled(missing.as_path(), cwd.as_path(), &invocation.cancellation_token).await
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
                            suggestions = nearest_existing_paths(missing.into(), cwd.into()) => suggestions,
                        };
                        if let Some(note) = suggestion_note(&suggestions) {
                            message.push_str(&note);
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
                let (base, base_native, convention) = match args.path_style {
                    PathStyle::CwdRelative => (&cwd_uri, &cwd, convention),
                    PathStyle::RootRelative => (&path, &root_native, root_convention),
                };
                let relative = render_listing_path(base_native, native.clone(), convention);
                // In either display mode, shortening must still address the
                // original entry (including Windows drive and UNC roots).
                if base.join(&relative).as_ref().is_ok_and(|joined| joined == uri) {
                    relative
                } else {
                    native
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
                "unexplored": outcome.unexplored.iter().map(|stop| {
                    let stop_path = display_path(&stop.path, stop.path.inferred_native_path_string());
                    let base = match args.path_style {
                        PathStyle::CwdRelative => &cwd_uri,
                        PathStyle::RootRelative => &path,
                    };
                    let addressable_subtree = !stop.partially_examined
                        && base.join(&stop_path).is_ok_and(|joined| joined == stop.path)
                        && stop.path.ancestors().skip(1).any(|ancestor| ancestor == path);
                    let recovery = walk_recovery(stop.known_reason(), stop.effective_limit, addressable_subtree, &options);
                    let mut row = json!({
                        "path": stop_path,
                        "reason": stop.reason,
                        "effectiveLimit": stop.effective_limit,
                        "partiallyExamined": stop.partially_examined,
                        "recovery": recovery,
                    });
                    if matches!(recovery, WalkRecovery::RetryWithHigherMaxEntries) {
                        row["recovery_arguments"] = json!({"path": args.path, "max_entries": MAX_ENTRIES});
                    }
                    row
                }).collect::<Vec<_>>(),
                "complete": complete,
            });
            if outcome.unexplored_omitted.is_some_and(|n| n > 0)
                || (outcome.unexplored_omitted.is_none() && outcome.truncated)
            {
                value["unexplored_omitted"] = json!(outcome.unexplored_omitted);
            }
            if let Some(linked) = &linked_root {
                value["linked_root"] = linked.report();
            }
            if args.path_style == PathStyle::RootRelative {
                value["path_style"] = json!("root_relative");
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
                    "scope": LISTING_SUMMARY_SCOPE,
                    "symlink_policy": LISTING_LINK_POLICY,
                });
            } else if outcome.gitignored_entries > 0 {
                // Summaries already report this as summary.skipped.gitignored.
                value["gitignored_omitted"] = json!(outcome.gitignored_entries);
            }
            // Compact display paths won't repair a cutoff in the underlying walk.
            let compact_paths_available = !outcome.truncated
                && args.path_style == PathStyle::CwdRelative
                && path != cwd_uri;
            let serialized = bounded_listing_json(&mut value, &options, compact_paths_available)?;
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
