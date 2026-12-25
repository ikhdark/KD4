//! Owns the provisional file changes shown before a patch starts.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use codex_apply_patch::Hunk;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::FileChange;
use codex_protocol::protocol::PatchApplyUpdatedEvent;

use crate::session::session::Session;

/// An empty snapshot withdraws only the provisional item. Keep ownership
/// through admission, including early returns and cancellation, until the
/// real file-change lifecycle has started.
pub(in crate::tools::handlers) struct PatchPreview {
    pub(super) session: Arc<Session>,
    pub(super) turn_id: String,
    pub(super) call_id: String,
    pub(super) started: bool,
}

impl PatchPreview {
    pub(super) fn publish(&self, changes: HashMap<PathBuf, FileChange>) {
        self.session.try_send_live_event(Event {
            id: self.turn_id.clone(),
            msg: EventMsg::PatchApplyUpdated(PatchApplyUpdatedEvent {
                call_id: self.call_id.clone(),
                changes,
            }),
        });
    }

    pub(super) fn started(mut self) {
        self.started = true;
    }
}

impl Drop for PatchPreview {
    fn drop(&mut self) {
        if !self.started {
            self.publish(HashMap::new());
        }
    }
}

pub(super) fn convert_apply_patch_hunks_to_protocol(hunks: &[Hunk]) -> HashMap<PathBuf, FileChange> {
    let mut changes = HashMap::new();
    for hunk in hunks {
        let path = hunk.source_path().to_path_buf();
        let change = match hunk {
            Hunk::AddFile { contents, .. } => FileChange::Add {
                content: contents.clone(),
            },
            Hunk::DeleteFile { .. } => FileChange::Delete {
                content: String::new(),
            },
            Hunk::UpdateFile {
                chunks, move_path, ..
            } => FileChange::Update {
                unified_diff: format_update_chunks_for_progress(chunks),
                move_path: move_path.clone(),
                // A parsed progress hunk has no resolved destination identity.
                move_path_uri: None,
            },
        };
        // Repeated in-place updates of one file apply in sequence; preview
        // all of their chunks rather than only the last hunk's.
        if let (
            Some(FileChange::Update {
                unified_diff,
                move_path: None,
                ..
            }),
            FileChange::Update {
                unified_diff: next,
                move_path: None,
                ..
            },
        ) = (changes.get_mut(&path), &change)
        {
            unified_diff.push_str(next);
            continue;
        }
        changes.insert(path, change);
    }
    changes
}

fn format_update_chunks_for_progress(chunks: &[codex_apply_patch::UpdateFileChunk]) -> String {
    let mut unified_diff = String::new();
    for chunk in chunks {
        match &chunk.change_context {
            Some(context) => {
                unified_diff.push_str(codex_apply_patch::CHANGE_CONTEXT_MARKER);
                unified_diff.push_str(context);
                unified_diff.push('\n');
            }
            None => {
                unified_diff.push_str(codex_apply_patch::EMPTY_CHANGE_CONTEXT_MARKER);
                unified_diff.push('\n');
            }
        }
        for line in &chunk.old_lines {
            unified_diff.push('-');
            unified_diff.push_str(line);
            unified_diff.push('\n');
        }
        for line in &chunk.new_lines {
            unified_diff.push('+');
            unified_diff.push_str(line);
            unified_diff.push('\n');
        }
        if chunk.is_end_of_file {
            unified_diff.push_str(codex_apply_patch::EOF_MARKER);
            unified_diff.push('\n');
        }
    }
    unified_diff
}
