//! Owns what the model is told when a patch does not match the files.

use std::path::PathBuf;

use codex_utils_path_uri::PathUri;

use crate::session::session::Session;
use crate::session::turn_context::TurnEnvironment;
use crate::tool_history::EvidenceAttribution;

const PATCH_CONTENT_UNLIKE_LATEST_READ: &str =
    "has the same SHA-256 as this session's latest recorded read_file snapshot; the patch does not match that content";
const SOURCE_CHANGED_SINCE_LATEST_READ: &str =
    "has a different SHA-256 from this session's latest recorded read_file snapshot; compare the same source representation before reconciling";

/// Says whether each mismatched file still has the content of this session's
/// latest read_file snapshot of it. Only exact snapshot hashes count: shell
/// reads leave no snapshot, and a hunk that edits an earlier hunk's result has
/// no file content to compare.
pub(super) async fn read_snapshot_note(
    session: &Session,
    environment: &TurnEnvironment,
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
    let paths = targets
        .iter()
        .map(|(path, _)| path.clone())
        .collect::<Vec<_>>();
    let status = session.clone_history().await.read_status_page(
        &paths,
        Some(&environment.environment_id),
        &Default::default(),
    );
    let rows = status["paths"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut note = String::new();
    for ((path, current), row) in targets.iter().zip(rows) {
        // Snapshots are newest first; without recorded recency and source
        // attribution, the first one is not known to be this file's latest.
        let latest = &row["snapshots"][0];
        let Some(read) = latest["source_sha256"].as_str() else {
            continue;
        };
        if latest["observation_recency"] != EvidenceAttribution::Recorded.as_str()
            || latest["source_attribution"] != EvidenceAttribution::Recorded.as_str()
        {
            continue;
        }
        let finding = if read == *current {
            PATCH_CONTENT_UNLIKE_LATEST_READ
        } else {
            SOURCE_CHANGED_SINCE_LATEST_READ
        };
        note.push_str(&format!("\n{} {finding}.", path.display()));
    }
    note
}
