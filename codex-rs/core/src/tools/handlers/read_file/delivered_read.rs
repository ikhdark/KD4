//! Owns recording a delivered read as knowledge later steps may rely on.

use crate::tools::context::ToolInvocation;

use super::arguments::ReadFileArgs;
use super::selection::SourceRead;

pub(super) async fn record_delivered_read(
    invocation: &ToolInvocation,
    args: &ReadFileArgs,
    source: &SourceRead,
    uri: &str,
    complete_obligation_read: bool,
) {
    let turn = &invocation.step_context.turn;
    let SourceRead { origin, canonical, rendered_from, .. } = source;
    let environment_id = &origin.environment_id;
    if source.original_utf8() && environment_id == "local"
        && turn.file_system_sandbox_policy().has_full_disk_read_access()
        && !invocation.cancellation_token.is_cancelled()
    {
        crate::tools::source_changes::remember(
            turn, &origin.resolved_path, uri, canonical, complete_obligation_read,
        );
    }
    crate::session::turn_execution::record_complete_obligation_read(
        invocation,
        &args.path,
        uri,
        environment_id,
        complete_obligation_read.then(|| rendered_from.as_ref()
            .map_or(canonical.sha256.as_str(), |rendered| rendered.sha256.as_str())),
    ).await;
}
