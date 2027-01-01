//! Owns what the host can name of the effects of a failed cell: how its commands ended and
//! which files of the repository were written since its first call.

use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;

use serde_json::Value as JsonValue;
use serde_json::json;

use crate::tools::code_mode::ExecContext;
use crate::tools::code_mode::packet::CodeModePacketReceipt;

const LIMIT: Duration = Duration::from_millis(1_500);
const MAX_FILES: usize = 40;
const MAX_COMMANDS: usize = 16;

#[derive(Default)]
pub(in crate::tools::code_mode) struct EffectsFound {
    /// No call of the cell still ran when it ended.
    pub(in crate::tools::code_mode) all_calls_ended: bool,
    commands: Vec<JsonValue>,
    /// By any process. `None` if Git did not answer in time.
    written_files: Option<Vec<String>>,
}

impl EffectsFound {
    pub(super) async fn collect(
        exec: &ExecContext,
        packet: &CodeModePacketReceipt,
        command_states: &[JsonValue],
    ) -> Self {
        let commands = command_states.iter().take(MAX_COMMANDS).map(|state| {
            let mut row = json!({"call_id": state["call_id"]});
            for key in ["exit_code", "session_id", "execution_state"] {
                if !state[key].is_null() {
                    row[key] = state[key].clone();
                }
            }
            row
        }).collect();
        let written_files = match packet.first_call_at {
            Some(since) => written_since(exec.turn.cwd().to_path_buf(), since, LIMIT).await,
            None => None,
        };
        Self {
            all_calls_ended: packet.owner_observed
                && packet.unsettled_nested_calls.is_empty()
                && packet.process_handles.is_empty(),
            commands,
            written_files,
        }
    }

    pub(in crate::tools::code_mode) fn attach(mut self, recovery: &mut JsonValue) {
        if !self.commands.is_empty() {
            recovery["commands"] = self.commands.into();
        }
        if let Some(files) = &mut self.written_files {
            let omitted = files.len().saturating_sub(MAX_FILES);
            files.truncate(MAX_FILES);
            recovery["files_written_since_first_call"] = json!(files);
            if omitted > 0 {
                recovery["omitted_written_files"] = omitted.into();
            }
        }
    }
}

/// The uncommitted files that Git lists and whose last write is not older than `since`.
pub(crate) async fn written_since(cwd: PathBuf, since: SystemTime, limit: Duration) -> Option<Vec<String>> {
    let root = codex_git_utils::get_git_repo_root(&cwd)?;
    let written = move |path: &str| {
        root.join(path).metadata().and_then(|file| file.modified()).is_ok_and(|at| at >= since)
    };
    let changes = codex_git_utils::working_changes(cwd, None, written);
    let changes = tokio::time::timeout(limit, changes).await.ok()?.ok()?;
    let mut files = changes.files.into_iter().map(|file| file.path).chain(changes.not_text).collect::<Vec<_>>();
    files.sort_unstable();
    (!changes.truncated).then_some(files)
}
