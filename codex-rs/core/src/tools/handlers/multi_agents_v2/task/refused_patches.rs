//! Names the worker's patches that never landed, so that root can open them as they were written.

use std::sync::PoisonError;

use codex_tools::CanonicalToolResult;

use crate::session::session::Session;

const ORIGIN: &str = "context:refused_patch";

fn kept_patch(thread: impl std::fmt::Display, artifact_id: &str, bytes: u64) -> String {
    format!("A patch of this worker did not land. Its whole text ({bytes} bytes) is kept: read_tool_output with artifact_id={artifact_id}, source_thread_id={thread}.")
}

/// One line for each. Without the artifact there is nothing to name.
pub(super) async fn kept(session: &Session) -> Vec<String> {
    let patches = session.services.retained_patches.lock().unwrap_or_else(PoisonError::into_inner).not_landed();
    let mut lines = Vec::with_capacity(patches.len());
    for patch in patches {
        let canonical = CanonicalToolResult::text(patch);
        match session.retain_exact_source(ORIGIN, &canonical).await {
            Ok(artifact_id) => lines.push(kept_patch(session.thread_id, &artifact_id, canonical.exact_bytes)),
            Err(error) => tracing::warn!(?error, "could not keep a refused patch for root"),
        }
    }
    lines
}
