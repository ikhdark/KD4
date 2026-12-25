//! Owns the ordering, kind mapping or diff text of displayed file changes.

use std::collections::HashMap;
use std::path::PathBuf;

use codex_protocol::protocol::FileChange;
use codex_utils_path_uri::PathUri;

use crate::protocol::v2::FileUpdateChange;
use crate::protocol::v2::PatchChangeKind;

pub fn convert_patch_changes(changes: &HashMap<PathBuf, FileChange>) -> Vec<FileUpdateChange> {
    let mut ordered: Vec<_> = changes
        .iter()
        .map(|(path, change)| (path.to_string_lossy(), path, change))
        .collect();
    // Preserve display order, but do not let the input map order decide ties:
    // the remote preview spends its text budget in this order.
    ordered.sort_unstable_by(|(a_display, a_path, _), (b_display, b_path, _)| {
        a_display
            .cmp(b_display)
            .then_with(|| a_path.as_os_str().cmp(b_path.as_os_str()))
    });
    ordered
        .into_iter()
        .map(|(display, path, change)| FileUpdateChange {
            path: display.into_owned(),
            path_uri: if path.to_str().is_none() {
                codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path_checked(path)
                    .ok()
                    .map(|path| PathUri::from_abs_path(&path))
            } else {
                None
            },
            kind: map_patch_change_kind(change),
            diff: format_file_change_diff(change),
        })
        .collect()
}

fn map_patch_change_kind(change: &FileChange) -> PatchChangeKind {
    match change {
        FileChange::Add { .. } => PatchChangeKind::Add,
        FileChange::Delete { .. } => PatchChangeKind::Delete,
        FileChange::Update {
            move_path,
            move_path_uri,
            ..
        } => PatchChangeKind::Update {
            move_path: move_path.clone(),
            move_path_uri: move_path_uri.clone(),
        },
    }
}

fn format_file_change_diff(change: &FileChange) -> String {
    match change {
        FileChange::Add { content } => content.clone(),
        FileChange::Delete { content } => content.clone(),
        FileChange::Update {
            unified_diff,
            move_path,
            ..
        } => {
            if let Some(path) = move_path {
                format!("{unified_diff}\n\nMoved to: {}", path.display())
            } else {
                unified_diff.clone()
            }
        }
    }
}
