//! Owns showing the turn's file diff to clients.

use std::path::PathBuf;

use tracing::instrument;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

#[instrument(target = "codex_core::session::turn", level = "trace", skip_all)]
pub(super) async fn turn_diff_display_roots(
    sess: &Session,
    turn_context: &TurnContext,
) -> Vec<(String, PathBuf)> {
    let mut roots = sess
        .services
        .git_workspace
        .snapshot(&turn_context.environments)
        .await
        .display_roots();
    if roots.is_empty()
        && let Some(cwd) = turn_context.environments.cwd()
    {
        roots.push((
            codex_exec_server::LOCAL_ENVIRONMENT_ID.to_owned(),
            cwd.to_path_buf(),
        ));
    }
    roots
}
