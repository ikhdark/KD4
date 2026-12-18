use std::collections::BTreeMap;
use std::time::Duration;

use codex_exec_server::WalkFilters;
use codex_exec_server::WalkOptions;
use codex_file_system::CopyOptions;
use codex_file_system::CreateDirectoryOptions;
use codex_file_system::ExecutorFileSystem;
use codex_file_system::ExecutorFileSystemFuture;
use codex_file_system::FileMetadata;
use codex_file_system::FileSystemReadStream;
use codex_file_system::FileSystemSandboxContext;
use codex_file_system::ReadDirectoryEntry;
use codex_file_system::ReadDirectoryOutcome;
use codex_file_system::RemoveOptions;
use codex_file_system::WalkDirectoryEntry;
use codex_file_system::WalkEntryMetadata;
use codex_file_system::WalkFileMetadata;
use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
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
    let frontier_count = frontier.len();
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
        "reason": "response_bytes",
        "effectiveLimit": limit,
        "partiallyExamined": true,
        "recovery": walk_recovery("response_bytes", limit, true),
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
            if let Some(item) = item
                && append_listing_row(&mut value[key], item, &mut remaining)
            {
                kept_frontier += usize::from(key == "unexplored");
            }
        }
    }
    value["unexplored_omitted"] = json!(frontier_count - kept_frontier);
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

fn walk_recovery(reason: &str, limit: usize, partially_examined: bool) -> &'static str {
    match (reason, partially_examined) {
        ("frontier_limit", _) => "partition_scope",
        ("gitignore_unavailable", _) => "retry_after_resolving_gitignore_error",
        (_, false) => "start_at_subtree",
        ("entry_limit", true) if limit < MAX_ENTRIES => "retry_with_higher_max_entries",
        ("response_bytes", true) => "reduce_output_or_use_alternate_enumerator",
        _ => "use_alternate_enumerator",
    }
}

#[derive(Default, Deserialize, PartialEq)]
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

// Reuse the native walk's filters, cutoffs, summaries and output budget.
// This backend exposes only the bounded no-follow operation used by that walk.
struct FixtureListing(&'static codex_sandboxing::RetrievalFixture);

fn unsupported<'a, T: 'a>() -> ExecutorFileSystemFuture<'a, T> {
    Box::pin(async { Err(std::io::ErrorKind::Unsupported.into()) })
}

impl ExecutorFileSystem for FixtureListing {
    fn read_directory_bounded_no_follow_for_walk<'a>(
        &'a self,
        path: &'a PathUri,
        max_entries: usize,
        include_metadata: bool,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome<WalkDirectoryEntry>> {
        Box::pin(async move {
            let native = path.inferred_native_path_string();
            let relative = std::path::Path::new(&native)
                .strip_prefix(self.0.root())
                .ok()
                .and_then(|path| path.to_str())
                .ok_or(std::io::ErrorKind::NotFound)?;
            let directory = self.0.scope(if relative.is_empty() { "." } else { relative })
                .ok_or(std::io::ErrorKind::NotFound)?;
            let files = self.0.files();
            if files.contains_key(&directory) {
                return Err(std::io::ErrorKind::NotADirectory.into());
            }
            let prefix = if directory.is_empty() { directory } else { format!("{directory}/") };
            let mut children = BTreeMap::new();
            let mut limit_reached = false;
            for (key, text) in files.range(prefix.clone()..) {
                let Some(relative) = key.strip_prefix(&prefix) else { break };
                let (name, is_directory) = relative.split_once('/')
                    .map_or((relative, false), |(name, _)| (name, true));
                if children.contains_key(name) {
                    continue;
                }
                if children.len() == max_entries {
                    limit_reached = true;
                    break;
                }
                children.insert(name, WalkDirectoryEntry::Entry {
                    file_name: name.to_string(),
                    metadata: Some(WalkEntryMetadata {
                        is_directory,
                        is_file: !is_directory,
                        is_symlink: false,
                        details: include_metadata.then(|| Box::new(WalkFileMetadata {
                            size: if is_directory { 0 } else { text.len() as u64 },
                            created_at_ms: None,
                            modified_at_ms: None,
                            readonly: Some(true),
                            is_symlink: false,
                        })),
                    }),
                });
            }
            Ok(ReadDirectoryOutcome {
                entries_examined: children.len(),
                entries: children.into_values().collect(),
                limit_reached,
            })
        })
    }

    fn canonicalize<'a>(
        &'a self,
        _: &'a PathUri,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, PathUri> {
        unsupported()
    }

    fn read_file<'a>(
        &'a self,
        _: &'a PathUri,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<u8>> {
        unsupported()
    }

    fn read_file_stream<'a>(
        &'a self,
        _: &'a PathUri,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileSystemReadStream> {
        unsupported()
    }

    fn write_file<'a>(
        &'a self,
        _: &'a PathUri,
        _: Vec<u8>,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        unsupported()
    }

    fn create_directory<'a>(
        &'a self,
        _: &'a PathUri,
        _: CreateDirectoryOptions,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        unsupported()
    }

    fn get_metadata<'a>(
        &'a self,
        _: &'a PathUri,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileMetadata> {
        unsupported()
    }

    fn read_directory<'a>(
        &'a self,
        _: &'a PathUri,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<ReadDirectoryEntry>> {
        unsupported()
    }

    fn remove<'a>(
        &'a self,
        _: &'a PathUri,
        _: RemoveOptions,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        unsupported()
    }

    fn copy<'a>(
        &'a self,
        _: &'a PathUri,
        _: &'a PathUri,
        _: CopyOptions,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        unsupported()
    }
}

impl ToolExecutor<ToolInvocation> for ListFilesHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("list_files")
    }

    fn spec(&self) -> ToolSpec {
        let mut depth = JsonSchema::integer(Some(
            "Maximum descendant depth, 0 for an immediate directory listing; default 8, clamped to 64 (returned in effective_walk_options).".into(),
        ));
        depth.minimum = Some(0.into());
        let mut entries = JsonSchema::integer(Some(
            "Maximum entries examined, including directories; with include patterns, maximum matching files returned instead while up to 50000 entries are examined. Default 2000, clamped to 50000 (returned in effective_walk_options).".into(),
        ));
        entries.minimum = Some(1.into());
        ToolSpec::Function(ResponsesApiTool {
            name: "list_files".into(),
            description: "List files and directories through the selected environment's filesystem without shell quoting. Start at a narrow path. For the same root and walk options, combine independently known include patterns in one call instead of repeating the walk; limits apply to the combined results, so check completeness. File include/exclude filters do not prune directories; with include patterns, entries are only matching files and directories are traversed without being listed. include/exclude/exclude_directories retain case-sensitive basename matching at every depth: * matches zero or more Unicode characters, ? one; other characters are literal and separators are forbidden. Explicit include_paths/exclude_paths/exclude_directory_paths match case-sensitive paths relative to the selected root, not cwd. Both / and \\ are pattern separators; * and ? cannot cross them, and whole-segment ** matches zero or more segments. Other characters are literal; no escaping, braces or character classes. Inclusion groups are unioned; either exclusion group wins. Only exclude_directories and exclude_directory_paths omit and prune directories; the selected root is never excluded. At most 64 patterns across all six groups, each 1–256 UTF-8 bytes without NUL. Path patterns forbid absolute/drive paths, colon, empty/dot/parent segments and embedded **; trailing or repeated separators are invalid. By default paths are relative to environment cwd or absolute when outside it; use path_style=root_relative for a compact inventory based at the response path. Directory symlinks are omitted and never followed. File symlinks (including dangling ones) describe the link itself, not its target. Optional include_metadata adds cheap enumeration metadata only, without content/MIME detection or extra per-entry probes; hidden directories are listed (except with include patterns) but not traversed unless include_hidden is true. By default, as in Git and ripgrep, .gitignore files apply only inside Git repositories: each entry is matched against those from its nearest enclosing repository root (a directory containing .git) down, and entries outside any repository are never gitignored. Ignored files and directories are omitted and pruned (gitignored_omitted counts them; a pruned directory counts once). The selected path is listed even inside an ignored directory. Set include_ignored=true to bypass these rules, independently of include_hidden. Global Git excludes, .git/info/exclude, .ignore and .rgignore are not applied. For an unfiltered audit omit all filters and set include_hidden=true and include_ignored=true. Ignore-file read, size or parse failures are explicit errors, never silently complete listings. complete refers only to this requested scope. Check truncated, errors, unexplored cutoff reasons, and effective_walk_options before claiming coverage. A confirmed missing local workspace directory returns exists:false and status:not_found, not an empty walk. Directories are mutable, not stable pages. A partially examined directory has no offset; another walk can repeat the same prefix, and file filters do not raise the hard raw examination cap. Check recovery on each cutoff; unexplored_omitted counts known cutoff records that could not fit in the response. Recover already returned entries with read_tool_output; it cannot recover unexamined entries.".into(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                ("path".into(), JsonSchema::string(Some("Directory path, relative to the environment cwd or absolute.".into()))),
                ("path_style".into(), JsonSchema::string_enum(
                    vec![json!("cwd_relative"), json!("root_relative")],
                    Some("With root_relative, nonabsolute entry, error and cutoff paths use the response's absolute path as their base, not cwd. Join them to that base in the selected environment before passing them to read_file or inspect_files (operation: \"list\"); '.' denotes the root. Paths that cannot be shortened losslessly are left unchanged. Default cwd_relative.".into()),
                )),
                ("max_depth".into(), depth),
                ("max_entries".into(), entries),
                ("max_directories".into(), JsonSchema { minimum: Some(1.into()), ..JsonSchema::integer(Some("Maximum directories traversed, including the root. Default min(max_entries,10000), or 10000 with include patterns; clamped to 10000.".into())) }),
                ("include_hidden".into(), JsonSchema::boolean(Some("Traverse hidden directories; default false.".into()))),
                ("include_ignored".into(), JsonSchema::boolean(Some("Include and traverse gitignored files/directories; default false. Independent of include_hidden, which must be set separately for hidden-directory traversal.".into()))),
                ("summary_only".into(), JsonSchema::boolean(Some("Aggregate during the existing scan instead of returning entries; default false. Returns summary with file/directory counts, logical file_bytes, scan counts, skipped counts by reason, and totals_complete. The selected root is excluded; directories count eligible discovered directories even with file includes. Bytes use enumeration metadata, counted per path (file links use link size; directory links are omitted and never followed). Filters, hidden/ignored policy and all scan limits still apply. Skipped counts cover observed entries/subtrees, not unknown descendants. Inaccessible entries have path errors; cutoffs and errors make totals partial. No content reads or second traversal; metadata can still require filesystem calls. Totals describe this requested scope at scan time, not a stable or whole-disk snapshot.".into()))),
                ("include_metadata".into(), JsonSchema::boolean(Some("Include per-entry metadata; default false (omitted from entries). Fields: size in bytes, created_at_ms and modified_at_ms (Unix milliseconds, null if unavailable), readonly (null if unavailable), is_symlink. Values describe the enumerated entry, never a file-link target; directory links are omitted. No content reads, MIME detection or additional per-entry metadata calls. An addressable classified entry without metadata has its own metadata_error (not repeated in errors) and complete=false. Other failures retain path/message in errors. summary_only returns no entries even when this option is true.".into()))),
                ("include".into(), JsonSchema::array(JsonSchema::string(None), Some("File basename patterns, unioned with include_paths. If both are empty or omitted, includes all files; otherwise only matching files are listed. Directories are still traversed.".into()))),
                ("exclude".into(), JsonSchema::array(JsonSchema::string(None), Some("File basename patterns omitted from results; exclusion wins over inclusion.".into()))),
                ("exclude_directories".into(), JsonSchema::array(JsonSchema::string(None), Some("Directory basename patterns omitted and never traversed, e.g. [\"node_modules\",\"target\"]. The explicitly selected root is never excluded.".into()))),
                ("include_paths".into(), JsonSchema::array(JsonSchema::string(None), Some("Case-sensitive file paths relative to the selected path, not cwd; unioned with include. Use / or \\ separators; * and ? match within a segment, whole-segment ** matches zero or more segments. Other characters are literal. Never prunes directories, e.g. [\"src/**/*.rs\"].".into()))),
                ("exclude_paths".into(), JsonSchema::array(JsonSchema::string(None), Some("Root-relative file path patterns using include_paths syntax. Either exclude or exclude_paths wins over either inclusion group. Never prunes directories.".into()))),
                ("exclude_directory_paths".into(), JsonSchema::array(JsonSchema::string(None), Some("Root-relative directory path patterns using include_paths syntax; matching directories are omitted and never traversed, e.g. [\"src/generated\"]. The selected root is never excluded.".into()))),
            ]), Some(vec!["path".into()]), Some(false.into())),
            output_schema: None,
        })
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
                                "exists":false, "status":"not_found", "entries":[], "total_entries":0,
                                "complete":true, "truncated":false, "errors":[],
                            }))));
                        }
                        let suggestions = tokio::select! {
                            biased;
                            _ = invocation.cancellation_token.cancelled() => Vec::new(),
                            result = tokio::time::timeout(
                                MISSING_PATH_SUGGESTION_TIMEOUT,
                                crate::tools::run_blocking_command_analysis(move || {
                                    super::command_search::nearest_existing_paths(missing.as_path(), cwd.as_path())
                                }),
                            ) => result.ok().and_then(Result::ok).unwrap_or_default(),
                        };
                        if !suggestions.is_empty() {
                            message.push_str("\nPossible existing paths (not verified replacements): ");
                            message.push_str(&suggestions.iter().map(|path| path.display().to_string()).collect::<Vec<_>>().join(", "));
                        }
                    }
                    return Err(FunctionCallError::structured(
                        codex_protocol::tool_failure::ToolFailure::no_effects(
                            codex_protocol::tool_failure::ToolFailureCode::Failed, message,
                        ).with_completed_execution(),
                    ));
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
                    "recovery": walk_recovery(&stop.reason, stop.effective_limit, stop.partially_examined),
                })).collect::<Vec<_>>(),
                "continuation_policy": "Cutoffs are re-examination scopes, not stable pages. A partially examined directory has no offset.",
                "complete": complete,
            });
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
        // As for the walk failure above, this owner only reads the filesystem.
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

