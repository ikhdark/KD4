//! The git_diff tool: which argument combinations map to which native inspection.

use codex_git_utils::DiffComparison;
use codex_git_utils::DiffInspection;
use codex_git_utils::DiffRequest;
use codex_git_utils::DiffSourceRequest;
use codex_git_utils::RangeTraversal;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::function_arguments_required;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
pub(super) use capture_limits::native_limit_retry;
use read_access::GIT_INSPECTION;
pub(super) use read_access::GitRead;
pub(super) use read_access::git_observation_output;
pub(super) use read_access::git_read_cancelled;
pub(super) use read_access::prepare_git_read;
use capture_limits::DEFAULT_MAX_COMMITS;
use capture_limits::add_capture_limit_guidance;
use capture_limits::default_limits;
use layer_encoding::LayerEncoding;
use layer_encoding::compact_layer_payloads;
use layer_encoding::encode_layer_payloads;

mod capture_limits;
mod layer_encoding;
mod read_access;
mod spec;

pub(crate) struct GitInspectionHandler;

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
                return Err(FunctionCallError::RespondToModel(function_arguments_required(GIT_INSPECTION)));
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
                    _ = invocation.cancellation_token.cancelled() => return Err(FunctionCallError::RespondToModel(git_read_cancelled("Git layer inspection"))),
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
                _ = invocation.cancellation_token.cancelled() => return Err(FunctionCallError::RespondToModel(git_read_cancelled(GIT_INSPECTION))),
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
