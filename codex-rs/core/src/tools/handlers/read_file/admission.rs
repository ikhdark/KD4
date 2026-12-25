//! Owns which parsed read_file requests may be served at all.

use codex_tool_artifacts::ToolOutputSelector;
use codex_tool_artifacts::source::structure::FileSelector;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::handlers::read_tool_output_spec::READ_TOOL_OUTPUT_MAX_SELECTORS;

use super::arguments::ReadFileArgs;
use super::read_cancelled;

const RESUME_INVENTORY_TAKES_NO_REVISION: &str =
    "omit revision, encoding and if_file_revision for host-owned resume inventory";

pub(super) fn admit_request(
    invocation: &ToolInvocation,
    args: &ReadFileArgs,
    script_consumer: bool,
) -> Result<(), FunctionCallError> {
    if args.full_snapshot && !script_consumer {
        return Err(FunctionCallError::RespondToModel(
            "full_snapshot is only supported inside Code Mode".into(),
        ));
    }
    if args.selectors.as_ref().is_some_and(|selectors| {
        selectors.is_empty() || selectors.len() > READ_TOOL_OUTPUT_MAX_SELECTORS
    }) {
        return Err(FunctionCallError::RespondToModel(format!(
            "read_file requires 1-{READ_TOOL_OUTPUT_MAX_SELECTORS} selectors"
        )));
    }
    if args.selectors.iter().flatten().any(|selector| {
        !matches!(
            selector,
            FileSelector::Structure(_)
                | FileSelector::Exact(
                    ToolOutputSelector::Bytes { .. }
                        | ToolOutputSelector::Lines { .. }
                        | ToolOutputSelector::Tail { .. }
                        | ToolOutputSelector::Search { .. }
                        | ToolOutputSelector::Section { .. }
                        | ToolOutputSelector::JsonPointer { .. }
                        | ToolOutputSelector::Structured { .. }
                )
        )
    }) {
        return Err(FunctionCallError::RespondToModel(
            "read_file supports bytes, lines, tail, search, section, json_pointer, structured, symbol, and enclosing selectors".to_string(),
        ));
    }
    if invocation.cancellation_token.is_cancelled() {
        return Err(read_cancelled());
    }
    let turn = &invocation.step_context.turn;
    if args.path == crate::turn_diff_tracker::TURN_DIFF_LOCATOR
        && (args.revision.is_some() || args.encoding.is_some() || args.if_file_revision.is_some()
            || !turn.file_system_sandbox_policy().has_full_disk_read_access())
    {
        return Err(FunctionCallError::RespondToModel(
            "Tracked patch history requires full read access and no file revision or encoding options.".into(),
        ));
    }
    if args.path == crate::session::resume_inventory::LOCATOR
        && (args.revision.is_some()
            || args.encoding.is_some() || args.if_file_revision.is_some())
    {
        return Err(FunctionCallError::RespondToModel(RESUME_INVENTORY_TAKES_NO_REVISION.into()));
    }
    Ok(())
}
