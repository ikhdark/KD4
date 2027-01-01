//! Owns recording a delivered read as knowledge later steps may rely on.

use crate::tools::context::ToolInvocation;

use super::selection::SourceRead;

pub(super) fn record_delivered_read(
    invocation: &ToolInvocation,
    source: &SourceRead,
    uri: &str,
    complete_read: bool,
) {
    let turn = &invocation.step_context.turn;
    let SourceRead { origin, canonical, .. } = source;
    if source.original_utf8()
        && !invocation.cancellation_token.is_cancelled()
    {
        crate::tools::source_changes::remember(
            turn, &origin.resolved_path, uri, canonical, complete_read,
        );
        // A selection carries the hash of the whole file, and a patch can name that.
        if canonical.complete
            && let Ok(path) = codex_utils_path_uri::PathUri::parse(uri)
            && let Ok(text) = std::str::from_utf8(&canonical.bytes)
        {
            crate::tools::read_revisions::remember(&path, text);
        }
    }
}
