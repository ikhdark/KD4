//! Owns the edits that a command makes to code files which its own text names, such as
//! `Set-Content src/a.js`. They need a run like the edits of a patch.

use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use codex_shell_command::launch::LaunchContents;
use codex_verification::runs::named_code;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::SharedTurnDiffTracker;
use crate::turn_diff_tracker::CommandEdit;
use crate::turn_diff_tracker::EditSource;

/// The files that a running command names, as they were when it started.
pub(crate) struct NamedFiles {
    at: SystemTime,
    files: Vec<NamedFile>,
}

struct NamedFile {
    path: PathBuf,
    before: EditSource,
    /// The command itself runs something after it has named the file for the last time.
    runs_after: bool,
}

impl NamedFiles {
    fn edits(self) -> Vec<CommandEdit> {
        let now = SystemTime::now();
        let edits = self.files.into_iter().map(|NamedFile { path, before, runs_after }| {
            let after = std::fs::read(&path).ok();
            before.finish(path, after.as_deref(), if runs_after { self.at } else { now })
        });
        edits.filter(|edit| edit.before != edit.after).collect()
    }
}

/// `text` is the command line as written.
pub(crate) async fn launching(
    tracker: &SharedTurnDiffTracker,
    call_id: &str,
    contents: &LaunchContents,
    text: &str,
    cwd: &Path,
) {
    if tracker.lock().await.is_read_only_command_call(call_id) {
        return;
    }
    let (contents, text, cwd) = (contents.clone(), text.to_owned(), cwd.to_path_buf());
    let named = tokio::task::spawn_blocking(move || {
        let at = SystemTime::now();
        let files = named_code(&contents, &text, &cwd).into_iter();
        let files = files.map(|(path, runs_after)| NamedFile { before: EditSource::read(&path), path, runs_after });
        NamedFiles { at, files: files.collect() }
    });
    if let Ok(named) = named.await && !named.files.is_empty() {
        tracker.lock().await.running_commands.insert(call_id.to_owned(), named);
    }
}

/// The files that the command has changed.
pub(crate) async fn ended(
    session: &Session,
    turn: &TurnContext,
    tracker: &SharedTurnDiffTracker,
    call_id: &str,
) -> Vec<PathBuf> {
    let Some(named) = tracker.lock().await.running_commands.remove(call_id) else { return Vec::new() };
    let edits = tokio::task::spawn_blocking(move || named.edits()).await.unwrap_or_default();
    if edits.is_empty() {
        return Vec::new();
    }
    let moved = tracker.lock().await.record_command_edits(&edits);
    crate::session::candidate::save_command_edits(session, turn, &edits, moved).await;
    let agents = &session.services.agent_control;
    if let Some(root) = agents.root_session_for_permissions(session.thread_id).await
        && !has_write_scope(session, turn).await
    {
        crate::session::candidate::record_worker_edits(&root, &edits);
    }
    edits.into_iter().filter(|edit| edit.after.is_some()).map(|edit| edit.path).collect()
}

/// The root agent learns from its scope what a worker changed. Without one nobody would.
async fn has_write_scope(session: &Session, turn: &TurnContext) -> bool {
    let Some(binding) = turn.agent_task_binding.get().cloned().flatten() else { return false };
    let tasks = session.services.agent_control.task_coordinator();
    tasks.get_agent_task_authorization(binding.assignment_id).await.is_ok_and(|task| !task.assignment.write_scope.is_empty())
}
