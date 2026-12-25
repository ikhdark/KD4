use std::collections::BTreeMap;

use codex_exec_server::CreateDirectoryOptions;
use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::wait_for_tool_environment;
use crate::tools::handlers::function_arguments_required;
use crate::tools::handlers::selected_environment_required;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

const SAVE_TURN_DIFF_DESCRIPTION: &str =
    "Save this turn's exact tracked net diff to .codex/gitdiff/<name>.patch by default, or directly to .codex/gitdiff/<name>.txt with extension=txt (identical patch bytes). Refuses partial diffs and occupied artifact names. After a discontinuity, select an available operation number to save its historical committed before/after receipt as <name>.operation-<number>.json instead. Operation receipts do not reconstruct an integrated diff or verify current source.";
const SAVE_TURN_DIFF_EXTENSION_DESCRIPTION: &str =
    "Filename extension for a net diff only; defaults to patch. Omit when selecting a historical operation.";
const SAVE_TURN_DIFF_OPERATION_DESCRIPTION: &str =
    "Optional historical operation number returned with a partial-diff refusal; omitted selects the net patch.";
const EXTENSION_WITH_OPERATION: &str =
    "extension applies only to a net diff; omit it when selecting operation";
pub(crate) const SAVE_TURN_DIFF_TOOL_NAME: &str = "save_turn_diff";
const GITDIFF_DIRECTORY: &str = ".codex/gitdiff";
const MAX_NAME_CHARS: usize = 100;

fn patch_name_description() -> String {
    format!(
        "Implementation name used as the file stem: 1-{MAX_NAME_CHARS} letters, digits, '.', '_' or '-', not starting with '.'."
    )
}

fn turn_diff_unavailable(operations: impl std::fmt::Display) -> String {
    format!(
        "The turn diff is unavailable because command effects could not be tracked. Historical operation receipts are not integrated patches: {operations}. Select operation explicitly to save a retained receipt; do not infer ownership from current reads."
    )
}

fn turn_diff_partial(paths: impl std::fmt::Display, operations: impl std::fmt::Display) -> String {
    format!(
        "The turn diff is partial. These paths have no exact integrated diff: {paths}. Historical operation receipts are available separately: {operations}. Select operation explicitly; do not reconstruct ownership from current reads."
    )
}

fn diff_artifact_exists(native_path: impl std::fmt::Display) -> String {
    format!(
        "refusing to replace existing diff artifact {native_path}; choose a new name"
    )
}

fn diff_save_needs_recovery(
    retained_path: impl std::fmt::Display,
    native_path: impl std::fmt::Display,
    message: impl std::fmt::Display,
) -> String {
    format!(
        "saving {native_path} requires recovery: {message}; retained object: {retained_path}. Do not replay the write."
    )
}

fn unattributed_changes_note(paths: impl std::fmt::Display) -> String {
    format!(
        "Changed during this turn outside its tracked edits, not in the patch: {paths}. Add any your own commands wrote."
    )
}

/// Writes the turn's exact apply_patch diff, so the model never rebuilds a
/// diff the harness already tracks.
pub(crate) struct SaveTurnDiffHandler;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveTurnDiffArgs {
    name: String,
    extension: Option<NetDiffExtension>,
    operation: Option<u64>,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum NetDiffExtension {
    #[default]
    Patch,
    Txt,
}

impl NetDiffExtension {
    fn as_str(self) -> &'static str {
        match self {
            Self::Patch => "patch",
            Self::Txt => "txt",
        }
    }
}

/// One request's export, read under a single tracker lock. Each refusal
/// carries the operation summary it reports.
enum TrackedExport {
    /// A retained historical receipt, or the summary when it is not retained.
    Operation(u64, Result<serde_json::Value, serde_json::Value>),
    /// The net diff with its environment, if this turn tracked any edits.
    Net(Option<(String, String)>),
    /// Paths the net diff cannot cover exactly, with the summary.
    Unexportable(Vec<String>, serde_json::Value),
}

impl ToolExecutor<ToolInvocation> for SaveTurnDiffHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(SAVE_TURN_DIFF_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(ResponsesApiTool {
            name: SAVE_TURN_DIFF_TOOL_NAME.into(),
            description: SAVE_TURN_DIFF_DESCRIPTION.into(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(
                BTreeMap::from([
                    (
                        "extension".into(),
                        JsonSchema {
                            enum_values: Some(vec![json!("patch"), json!("txt")]),
                            ..JsonSchema::string(Some(SAVE_TURN_DIFF_EXTENSION_DESCRIPTION.into()))
                        },
                    ),
                    (
                        "name".into(),
                        JsonSchema::string(Some(patch_name_description())),
                    ),
                    (
                        "operation".into(),
                        JsonSchema {
                            minimum: Some(1.into()),
                            ..JsonSchema::integer(Some(SAVE_TURN_DIFF_OPERATION_DESCRIPTION.into()))
                        },
                    ),
                ]),
                Some(vec!["name".into()]),
                Some(false.into()),
            ),
            output_schema: None,
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(FunctionCallError::RespondToModel(function_arguments_required("save_turn_diff")));
            };
            let args: SaveTurnDiffArgs = parse_arguments(arguments)?;
            let name = validated_patch_name(&args.name)?;
            if args.operation.is_some() && args.extension.is_some() {
                return Err(FunctionCallError::RespondToModel(EXTENSION_WITH_OPERATION.into()));
            }
            let (export, unattributed) = {
                let tracker = invocation.tracker.lock().await;
                let export = match args.operation {
                    Some(sequence) => TrackedExport::Operation(
                        sequence,
                        tracker
                            .owned_operation_receipt(sequence)
                            .ok_or_else(|| tracker.owned_operation_summary()),
                    ),
                    None => match tracker.exact_export_diff(None) {
                        Ok(diff) => TrackedExport::Net(diff),
                        Err(paths) => {
                            TrackedExport::Unexportable(paths, tracker.owned_operation_summary())
                        }
                    },
                };
                (export, tracker.unattributed_display_paths())
            };
            let mut receipt_files = 0;
            let mut export_environment = None;
            let diff = match export {
                TrackedExport::Operation(sequence, receipt) => {
                    let receipt = receipt.map_err(|operations| {
                        FunctionCallError::RespondToModel(format!(
                            "operation {sequence} is not retained; {operations}"
                        ))
                    })?;
                    receipt_files = receipt["changes"].as_array().map_or(0, Vec::len);
                    serde_json::to_string_pretty(&receipt)
                        .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?
                }
                TrackedExport::Net(Some((environment, diff))) => { export_environment = Some(environment); diff },
                TrackedExport::Net(None) => {
                    return Err(FunctionCallError::RespondToModel(
                        "This turn has no tracked apply_patch edits to save.".into(),
                    ));
                }
                TrackedExport::Unexportable(paths, operations) if paths.is_empty() => {
                    return Err(FunctionCallError::RespondToModel(turn_diff_unavailable(&operations)));
                }
                TrackedExport::Unexportable(paths, operations) => {
                    return Err(FunctionCallError::RespondToModel(turn_diff_partial(paths.join(", "), &operations)));
                }
            };
            let environment = wait_for_tool_environment(
                &invocation.step_context.environments,
                &invocation.cancellation_token,
            )
            .await?
            .ok_or_else(|| {
                FunctionCallError::RespondToModel(selected_environment_required("save_turn_diff"))
            })?;
            if export_environment.as_ref().is_some_and(|id| id != &environment.environment_id) {
                return Err(FunctionCallError::RespondToModel(
                    "The tracked diff belongs to a different execution environment.".into(),
                ));
            }
            let directory = environment
                .cwd()
                .join(GITDIFF_DIRECTORY)
                .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
            let path = directory
                .join(&match args.operation {
                    Some(sequence) => format!("{name}.operation-{sequence}.json"),
                    None => format!("{name}.{}", args.extension.unwrap_or_default().as_str()),
                })
                .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
            let filesystem = environment.environment.get_filesystem();
            let native_path = path.inferred_native_path_string();
            let save_error = |error: std::io::Error| {
                FunctionCallError::RespondToModel(format!("unable to save {native_path}: {error}"))
            };
            filesystem
                .create_directory(
                    &directory,
                    CreateDirectoryOptions { recursive: true },
                )
                .await
                .map_err(save_error)?;
            let mut cleanup_required = None;
            match filesystem
                .mutate_file_if_matches(&path, None, Some(diff.as_bytes().to_vec()))
                .await
                .map_err(save_error)?
            {
                codex_exec_server::FileMutationOutcome::Committed
                | codex_exec_server::FileMutationOutcome::CommittedObject { .. }
                | codex_exec_server::FileMutationOutcome::CommittedRetained { .. }
                | codex_exec_server::FileMutationOutcome::Unchanged => {}
                codex_exec_server::FileMutationOutcome::CommittedCleanupRequired { retained_path, message } => {
                    cleanup_required = Some(json!({"retained_path": retained_path.display().to_string(), "message": message}));
                }
                codex_exec_server::FileMutationOutcome::Conflict => {
                    return Err(FunctionCallError::RespondToModel(diff_artifact_exists(&native_path)));
                }
                codex_exec_server::FileMutationOutcome::RecoveryRequired {
                    retained_path,
                    message,
                } => {
                    return Err(FunctionCallError::RespondToModel(diff_save_needs_recovery(retained_path.display(), &native_path, &message)));
                }
            }
            let mut result = json!({
                "path": native_path,
                "environment_id": environment.environment_id,
                "replay_root": environment.cwd().to_string(),
                "files": if args.operation.is_some() { receipt_files } else { diff.lines().filter(|line| line.starts_with("diff --git ")).count() },
                "bytes": diff.len(),
                "scope": if args.operation.is_some() { "historical_committed_operation" } else { "tracked_net_patch" },
                "current_source_verified": false,
                "coherent_snapshot_verified": false,
            });
            if let Some(cleanup_required) = cleanup_required {
                result["cleanup_required"] = cleanup_required;
            }
            if !unattributed.is_empty() {
                // Another writer's change, or an undeclared effect of this turn's commands.
                result["unattributed_changes"] = json!(unattributed_changes_note(crate::session::turn_execution::bounded_path_list(&unattributed)));
            }
            Ok(boxed_tool_output(JsonToolOutput::new(result)))
        })
    }
}

impl CoreToolRuntime for SaveTurnDiffHandler {}

fn validated_patch_name(name: &str) -> Result<&str, FunctionCallError> {
    let valid = (1..=MAX_NAME_CHARS).contains(&name.chars().count())
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if valid {
        Ok(name)
    } else {
        Err(FunctionCallError::RespondToModel(format!(
            "name must be 1-{MAX_NAME_CHARS} letters, digits, '.', '_' or '-', not starting with '.'"
        )))
    }
}

