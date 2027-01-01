//! Owns what the model is told when a patch meets files that it does not match or that others changed.

use std::path::Path;
use std::path::PathBuf;

use codex_utils_path_uri::PathUri;

use crate::session::session::Session;
use crate::tools::handlers::workspace;

const PATCH_CONTENT_UNLIKE_LATEST_READ: &str =
    "has the same SHA-256 as this session's latest recorded read_file snapshot; the patch does not match that content";
const SOURCE_CHANGED_SINCE_LATEST_READ: &str =
    "has a different SHA-256 from this session's latest recorded read_file snapshot; compare the same source representation before reconciling";

const APPLIED_BESIDE_LATER_CHANGE: &str = concat!(
    "This file changed after the revision that the patch names. The patch was applied beside that change, and both are in the file. ",
    "Check only whether they fit together. Line numbers and hashes from before this patch no longer hold.",
);
const LATER_CHANGE_SUFFICES: &str = concat!(
    "This file changed after the revision that the patch names, and already holds what the patch would do. Nothing was written to it. ",
    "Line numbers and hashes from that revision no longer hold.",
);

/// One entry for each file that had changed since the revision that the patch names. The activity
/// lists other sessions only, so it is empty for this session's own edit.
pub(super) async fn merged_edits(
    home: &Path, owner: &str, delta: &codex_apply_patch::AppliedPatchDelta,
) -> Vec<serde_json::Value> {
    let mut entries = Vec::new();
    for file in delta.merged() {
        let Ok(path) = file.path.to_abs_path() else { continue };
        // Another hunk of the patch can have written to the file all the same.
        let is_written = delta.changes().iter().any(|change| *change.path_uri() == file.path);
        let note = if is_written { APPLIED_BESIDE_LATER_CHANGE } else { LATER_CHANGE_SUFFICES };
        entries.push(serde_json::json!({
            "kind": codex_code_mode::MERGED_WITH_LATER_CHANGE, "path": path.as_path(), "note": note,
            "later_change": file.later_change.as_ref(),
            "workspace_activity": workspace::read_activity(home, path.as_path(), owner).await,
        }));
    }
    entries
}

/// Names the sessions that changed the files of a refused patch, as far as their edits were recorded.
pub(super) async fn other_writers_note(home: &Path, owner: &str, files: Vec<PathUri>) -> String {
    let mut note = String::new();
    for path in files.iter().take(8) {
        if let Ok(path) = path.to_abs_path()
            && let Some(activity) = workspace::read_activity(home, path.as_path(), owner).await
        {
            note.push_str(&format!("\nworkspace_activity {}: {activity}", path.as_path().display()));
        }
    }
    note
}

/// Says whether each mismatched file still has the content of this session's
/// latest read_file snapshot of it. Only exact snapshot hashes count: shell
/// reads leave no snapshot, and a hunk that edits an earlier hunk's result has
/// no file content to compare.
pub(super) async fn read_snapshot_note(
    session: &Session,
    mismatches: &[codex_apply_patch::PatchContextMismatch],
) -> String {
    let mut targets = Vec::<(PathBuf, &str)>::new();
    for mismatch in mismatches {
        let Ok(uri) = PathUri::parse(&mismatch.canonical_path) else {
            continue;
        };
        let path = PathBuf::from(uri.inferred_native_path_string());
        if mismatch.edits_result_of_hunk.is_none() && !targets.iter().any(|(seen, _)| *seen == path)
        {
            targets.push((path, mismatch.current_content_sha256.as_str()));
            if targets.len() == 4 {
                break;
            }
        }
    }
    if targets.is_empty() {
        return String::new();
    }
    let history = session.clone_history().await;
    let mut note = String::new();
    for (path, current) in &targets {
        // Without recorded recency and source attribution, the first read is
        // not known to be this file's latest.
        let Some(latest) = history
            .recorded_reads(path)
            .into_iter()
            .next()
            .filter(|read| read.attributed && read.observed.is_some())
        else {
            continue;
        };
        let finding = if latest.source_sha256 == *current {
            PATCH_CONTENT_UNLIKE_LATEST_READ
        } else {
            SOURCE_CHANGED_SINCE_LATEST_READ
        };
        note.push_str(&format!("\n{} {finding}.", path.display()));
    }
    note
}
