use std::path::PathBuf;

use codex_git_utils::DiffComparison;
use codex_git_utils::DiffInspection;
use codex_git_utils::DiffRequest;
use codex_git_utils::DiffSourceRequest;
use codex_git_utils::PatchEncoding;
use codex_git_utils::RangeTraversal;
use codex_tools::JsonToolOutput;
use codex_tools::ToolName;
use codex_tools::ToolOutput;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde_json::json;

use crate::FunctionCallError;
use crate::session::turn_context::TurnEnvironment;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::wait_for_tool_environment;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

mod spec;

pub(crate) struct GitInspectionHandler;

pub(super) enum GitRead<'a> {
    Diff,
    Status,
    Conflicts,
    Blame,
    Classify(&'a str),
}

/// Authorize the selected environment and resolve the repository directory
/// before starting Git. Each operation owns its own cancellation and delivery.
pub(super) async fn prepare_git_read(
    invocation: &ToolInvocation,
    operation: GitRead<'_>,
) -> Result<(TurnEnvironment, PathBuf), FunctionCallError> {
    const RESTRICTED: &str = "; remote/restricted reads are unsupported";
    let (label, restriction, repository) = match operation {
        GitRead::Diff => ("Git inspection", RESTRICTED, None),
        GitRead::Status => ("git_status", RESTRICTED, None),
        GitRead::Conflicts => ("git_conflicts", RESTRICTED, None),
        GitRead::Blame => ("git_blame", "; remote/restricted Git reads are not supported", None),
        GitRead::Classify(path) => ("classify_paths", "", Some(path)),
    };
    let environment = wait_for_tool_environment(
        &invocation.step_context.environments,
        &invocation.cancellation_token,
    )
    .await?
    .ok_or_else(|| {
        FunctionCallError::RespondToModel(format!(
            "{label} requires a selected local environment"
        ))
    })?;
    if !invocation
        .step_context
        .turn
        .file_system_sandbox_policy()
        .has_full_disk_read_access()
    {
        return Err(FunctionCallError::RespondToModel(format!(
            "{label} requires a local environment with full disk read access{restriction}"
        )));
    }
    tokio::select! {
        biased;
        () = invocation.cancellation_token.cancelled() => {
            return Err(FunctionCallError::RespondToModel(format!(
                "{label} cancelled while waiting for the workspace baseline; no repository writes were requested"
            )));
        }
        () = crate::tools::parallel::wait_for_workspace_baseline() => {}
    }
    let cwd = match repository {
        Some(path) => environment
            .cwd()
            .join(path)
            .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?
            .to_abs_path(),
        None => environment.cwd().to_abs_path(),
    }
    .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
    Ok((environment, cwd.to_path_buf()))
}

pub(super) async fn git_observation_output(
    mut value: serde_json::Value,
    environment_id: &str,
    invocation: &ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    value["environment_id"] = json!(environment_id);
    crate::tools::context::deliver_exact_or_retain(JsonToolOutput::new(value), invocation).await
}

/// Omitted (max_patch_bytes, max_files) keep a complete direct response within
/// the default ~10k-token (~40 KB JSON) delivery budget; Code Mode may ask more.
fn default_limits(range: bool) -> (usize, usize) {
    if range {
        (8 * 1024, 30)
    } else {
        (16 * 1024, 50)
    }
}
const DEFAULT_MAX_COMMITS: usize = 50;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    comparison: Option<DiffComparison>,
    #[serde(default)]
    layer_view: bool,
    if_layer_sha256: Option<String>,
    layer_encoding: Option<LayerEncoding>,
    #[serde(default)]
    compact_layer_contents: bool,
    #[serde(default)]
    include_history: bool,
    #[serde(default)]
    use_merge_base: bool,
    #[serde(default)]
    select_after_renames: bool,
    base: Option<String>,
    head: Option<String>,
    literal_history: Option<String>,
    #[serde(default)]
    paths: Vec<String>,
    max_patch_bytes: Option<usize>,
    max_files: Option<usize>,
    source_ranges: Option<DiffSourceRequest>,
    traversal: Option<RangeTraversal>,
    max_commits: Option<usize>,
}

#[derive(Clone, Copy, Default, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum LayerEncoding {
    #[default]
    Utf8OrHex,
    Hex,
}

impl ToolExecutor<ToolInvocation> for GitInspectionHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("git_diff")
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        spec::create_git_inspection_tool()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let inspected = async move {
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(FunctionCallError::RespondToModel(
                    "Git inspection requires function arguments".into(),
                ));
            };
            let args: Arguments = parse_arguments(arguments)?;
            let range = args.include_history;
            let literal_history = args.literal_history.is_some();
            if range && args.source_ranges.is_some()
                || !range && (args.traversal.is_some() || !literal_history && args.max_commits.is_some())
            {
                return Err(FunctionCallError::RespondToModel(
                    "arguments do not match the selected Git inspection tool".into(),
                ));
            }
            let comparison = args.comparison.ok_or_else(|| {
                FunctionCallError::RespondToModel("comparison is required".into())
            })?;
            if literal_history
                && (range
                    || comparison != DiffComparison::Revisions
                    || args.base.is_some()
                    || args.use_merge_base
                    || args.select_after_renames
                    || args.max_patch_bytes.is_some()
                    || args.max_files.is_some()
                    || args.source_ranges.is_some()
                    || args.traversal.is_some())
            {
                return Err(FunctionCallError::RespondToModel(
                    "literal_history requires comparison:revisions with head and paths; only max_commits may be combined".into(),
                ));
            }
            if args.include_history && !matches!(comparison, DiffComparison::Revisions) {
                return Err(FunctionCallError::RespondToModel(
                    "include_history requires comparison:revisions with base and head".into(),
                ));
            }
            if args.use_merge_base && (range || comparison != DiffComparison::Revisions) {
                return Err(FunctionCallError::RespondToModel(
                    "use_merge_base requires comparison:revisions without include_history".into(),
                ));
            }
            if (args.if_layer_sha256.is_some() || args.layer_encoding.is_some() || args.compact_layer_contents)
                && !args.layer_view
                || args.layer_view
                    && (range || literal_history || comparison != DiffComparison::Staged || args.use_merge_base
                        || args.select_after_renames || args.paths.len() != 1 || args.base.is_some() || args.head.is_some()
                        || args.source_ranges.is_some() || args.max_files.is_some()
                        || args.max_patch_bytes.is_some())
            {
                return Err(FunctionCallError::RespondToModel(
                    "layer_view requires comparison:staged, one exact paths entry, and no diff options".into(),
                ));
            }
            if args.select_after_renames
                && (range || comparison != DiffComparison::Revisions || args.paths.is_empty())
            {
                return Err(FunctionCallError::RespondToModel(
                    "select_after_renames requires comparison:revisions without include_history and with paths".into(),
                ));
            }
            let (environment, cwd) = prepare_git_read(&invocation, GitRead::Diff).await?;
            if args.layer_view {
                let operation = DiffInspection::inspect_path_layers(
                    cwd,
                    args.paths.into_iter().next().unwrap_or_else(|| unreachable!("one validated path")),
                    args.if_layer_sha256,
                );
                let layers = tokio::select! {
                    _ = invocation.cancellation_token.cancelled() => return Err(FunctionCallError::RespondToModel("Git layer inspection cancelled; no repository writes were requested".into())),
                    result = operation => result.map_err(FunctionCallError::RespondToModel)?,
                };
                let mut value = serde_json::to_value(layers)
                    .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
                let encoding = args.layer_encoding.unwrap_or_default();
                if args.compact_layer_contents {
                    compact_layer_payloads(&mut value, encoding);
                } else {
                    encode_layer_payloads(&mut value, encoding);
                }
                return git_observation_output(value, &environment.environment_id, &invocation).await;
            }
            let (default_patch, default_files) = default_limits(range);
            let max_patch_bytes = args.max_patch_bytes.unwrap_or_else(|| {
                if args.source_ranges.is_some() { 0 } else { default_patch }
            });
            let max_files = args.max_files.unwrap_or(default_files);
            let max_commits = args.max_commits.unwrap_or(DEFAULT_MAX_COMMITS);
            let request = DiffRequest {
                comparison,
                use_merge_base: args.use_merge_base,
                select_after_renames: args.select_after_renames,
                base: args.base,
                head: args.head,
                paths: args.paths,
                max_patch_bytes,
                max_files,
                metadata_only: max_patch_bytes == 0 && args.source_ranges.is_none(),
                source_ranges: args.source_ranges,
            };
            let operation = async {
                if let Some(literal) = args.literal_history {
                    serde_json::to_value(
                        request
                            .inspect_literal_history(
                                cwd,
                                literal,
                                max_commits,
                            )
                            .await?,
                    )
                } else if range {
                    serde_json::to_value(
                        codex_git_utils::summarize_commit_range(
                            cwd,
                            request,
                            args.traversal.unwrap_or(RangeTraversal::AllParents),
                            max_commits,
                        )
                        .await?,
                    )
                } else {
                    serde_json::to_value(codex_git_utils::inspect_diff(cwd, request).await?)
                }
                .map_err(|error| error.to_string())
            };
            let mut output = tokio::select! {
                _ = invocation.cancellation_token.cancelled() => return Err(FunctionCallError::RespondToModel("Git inspection cancelled; no repository writes were requested".into())),
                result = operation => result.map_err(FunctionCallError::RespondToModel)?,
            };
            add_capture_limit_guidance(
                &mut output, range, literal_history, max_patch_bytes, max_files, max_commits,
            );
            git_observation_output(output, &environment.environment_id, &invocation).await
        };
        // Native Git reads request no fetches or repository writes; a legacy
        // failure leaves no effects to recover.
        Box::pin(async move {
            inspected
                .await
                .map_err(super::read_tool_output::settled_recovery_failure)
        })
    }
}

impl CoreToolRuntime for GitInspectionHandler {
    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }
}

/// Suggest a larger capture only when the effective native limit permits one.
pub(super) fn native_limit_retry(argument: &str, requested: usize, ceiling: usize) -> String {
    if requested < ceiling {
        format!(" Increase {argument} above {requested} (up to {ceiling}) on a fresh native observation first.")
    } else {
        String::new()
    }
}

fn add_capture_limit_guidance(
    value: &mut serde_json::Value,
    range: bool,
    literal_history: bool,
    max_patch_bytes: usize,
    max_files: usize,
    max_commits: usize,
) {
    let endpoint = if range { &value["endpoint_diff"] } else { &*value };
    let mut guidance = Vec::new();
    if endpoint["files_truncated"] == true {
        let retry = native_limit_retry("max_files", max_files, 1000);
        guidance.push(format!("File records cap at 1000.{retry} If the native limit is insufficient, partition a fresh observation by nonoverlapping literal paths; for unknown paths beyond a wide prefix, stream the Git raw file inventory in an authorized read-only Git workflow."));
    }
    if max_patch_bytes > 0 && endpoint["patch_truncated"] == true {
        let retry = native_limit_retry("max_patch_bytes", max_patch_bytes, 131_072);
        guidance.push(format!("Patch text caps at 131072 bytes (65536 raw bytes for hex).{retry} If the native limit is insufficient, use narrower literal paths where possible. For a single oversized file, stream the patch in an authorized read-only Git workflow using the reported git_args/captured revisions and equivalent safety setup; mutable endpoints may change, and post-rename filtered results also need path projection."));
    }
    if value["commits_truncated"] == true {
        let ceiling = if literal_history { 100 } else { 1000 };
        let retry = native_limit_retry("max_commits", max_commits, ceiling);
        guidance.push(if literal_history {
            format!("Literal history caps at 100 commits.{retry} If the native limit is insufficient, use an authorized read-only Git log at the returned head on the same literal paths, counting matching added/deleted lines without merging or following renames; Git's count alone does not limit matching commits.")
        } else {
            format!("Commit records cap at 1000.{retry} If the native limit is insufficient, stream a read-only Git log of the captured base..head commit IDs with --topo-order and the same first-parent selection, without filtering by paths.")
        });
    }
    if !guidance.is_empty() {
        value["capture_limit_guidance"] = json!(guidance);
    }
}

const PATH_LAYERS: [&str; 3] = ["committed", "index", "worktree"];

fn encode_layer_payloads(value: &mut serde_json::Value, encoding: LayerEncoding) {
    for layer in PATH_LAYERS {
        if let Some(content) = value[layer].as_object_mut() {
            encode_layer_body(content, encoding);
        }
    }
}

fn encode_layer_body(
    content: &mut serde_json::Map<String, serde_json::Value>,
    encoding: LayerEncoding,
) {
    let utf8 = if matches!(encoding, LayerEncoding::Utf8OrHex) {
        content.get("data_hex")
            .and_then(serde_json::Value::as_str)
            .and_then(|data| hex::decode(data).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok())
    } else {
        None
    };
    if let Some(text) = utf8 {
        content.remove("data_hex");
        content.insert("data_encoding".into(), json!(PatchEncoding::Utf8));
        content.insert("data_utf8".into(), json!(text));
    } else {
        content.insert("data_encoding".into(), json!(PatchEncoding::Hex));
    }
}

/// Move exact duplicate bodies to an observation-local table. Each layer
/// keeps its own mode/OID, byte count and raw SHA-256.
fn compact_layer_payloads(value: &mut serde_json::Value, encoding: LayerEncoding) {
    let mut bodies: Vec<serde_json::Value> = Vec::new();
    for layer in PATH_LAYERS {
        let Some(content) = value[layer].as_object_mut() else {
            continue;
        };
        let mut payload = serde_json::Map::new();
        if let Some(hex) = content.remove("data_hex") {
            payload.insert("data_hex".into(), hex);
        }
        let payload = serde_json::Value::Object(payload);
        let index = bodies.iter().position(|body| body == &payload).unwrap_or_else(|| {
            let index = bodies.len();
            bodies.push(payload);
            index
        });
        content.insert("content_index".into(), json!(index));
    }
    for body in &mut bodies {
        if let Some(payload) = body.as_object_mut() {
            encode_layer_body(payload, encoding);
        }
    }
    value["layer_contents"] = serde_json::Value::Array(bodies);
}
