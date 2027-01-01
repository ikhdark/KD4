//! After a patch, points out what it means for the code around it: uses that no longer fit, who
//! uses a changed declaration, and what nothing uses any more.

use std::time::Duration;

use codex_apply_patch::AppliedPatchDelta;
use codex_code_graph::index::index_for;
use codex_code_graph::index::is_source;
use codex_code_graph::index::relative;
use codex_code_graph::queries::FileVersions;
use codex_code_graph::queries::after_patch::AfterPatch;
use codex_code_graph::queries::after_patch::after_patch;
use serde_json::Value;
use serde_json::json;

use super::on_worker;

/// Diagnostic kind of a changed declaration whose other uses were left behind.
pub(crate) use codex_code_mode::STALE_USES;
/// Diagnostic kind of changed declarations that are used elsewhere, as far as known still rightly.
pub(crate) const CHANGED_DECLARATIONS: &str = "changed_declarations";
/// Diagnostic kind of declarations that lost their last use.
pub(crate) const WITHOUT_USES: &str = "without_uses";

/// The patch is done already; its receipt does not wait longer than this for a hint.
/// A first index that takes longer is kept, so the next patch finds it ready.
const LIMIT: Duration = Duration::from_secs(3);

/// Rows of the two kinds that ask for no change.
const REPORTED: usize = 6;

const STALE_USES_MESSAGE: &str = "These uses outside the patch still rely on the old declaration. Update them, or ignore this if a later patch will.";
const CHANGED_DECLARATIONS_MESSAGE: &str = "These declarations changed and are used outside the patch. Types and visibility were not checked there.";
const WITHOUT_USES_MESSAGE: &str = "The patch dropped a use of these names, and nothing in the checkout uses them now.";

/// Empty for most patches. Finding nothing proves nothing.
pub(crate) async fn stale_use_diagnostics(delta: &AppliedPatchDelta) -> Vec<Value> {
    let Some((root, files)) = versions(delta) else { return Vec::new() };
    let found = on_worker(move |cancelled| after_patch(&index_for(&root), &files, LIMIT, cancelled));
    let found = match tokio::time::timeout(LIMIT, found).await {
        Ok(Ok(Ok(found))) => found,
        Ok(Ok(Err(error))) => {
            tracing::debug!(%error, "no stale-use check for this patch");
            return Vec::new();
        }
        Ok(Err(error)) => {
            tracing::warn!(%error, "stale-use check failed");
            return Vec::new();
        }
        Err(_) => return Vec::new(),
    };
    diagnostics(found)
}

fn diagnostics(found: AfterPatch) -> Vec<Value> {
    let AfterPatch { stale, mut changed, mut without_uses } = found;
    let mut rows: Vec<Value> = stale.iter().filter_map(|stale| {
        let mut row = serde_json::to_value(stale).ok()?;
        row["kind"] = STALE_USES.into();
        row["advisory"] = true.into();
        row["message"] = STALE_USES_MESSAGE.into();
        Some(row)
    }).collect();
    let mut note = |kind: &str, field: &str, shown: Value, omitted: usize, message: &str| {
        let mut row = json!({"kind": kind, "advisory": true, "message": message, field: shown});
        if omitted > 0 {
            row["omitted"] = omitted.into();
        }
        rows.push(row);
    };
    if !changed.is_empty() {
        let omitted = changed.len().saturating_sub(REPORTED);
        changed.truncate(REPORTED);
        note(CHANGED_DECLARATIONS, "declarations", json!(changed), omitted, CHANGED_DECLARATIONS_MESSAGE);
    }
    if !without_uses.is_empty() {
        let omitted = without_uses.len().saturating_sub(REPORTED);
        without_uses.truncate(REPORTED);
        note(WITHOUT_USES, "symbols", json!(without_uses), omitted, WITHOUT_USES_MESSAGE);
    }
    rows
}

/// The source files of one repository before and after the patch.
fn versions(delta: &AppliedPatchDelta) -> Option<(std::path::PathBuf, Vec<FileVersions>)> {
    let first = delta.changes().first()?;
    let root = codex_git_utils::get_git_repo_root(first.path.as_path())?;
    let root = dunce::canonicalize(&root).unwrap_or(root);
    let mut files: Vec<FileVersions> = Vec::new();
    let mut record = |path: &std::path::Path, before: Option<&str>, after: Option<&str>| {
        // A deleted file has no canonical form of its own, but its folder usually has.
        let folder = path.parent().and_then(|folder| dunce::canonicalize(folder).ok());
        let plain = folder.zip(path.file_name()).map_or_else(|| path.to_path_buf(), |(folder, name)| folder.join(name));
        let Some(path) = relative(&root, &plain).filter(|path| is_source(path)) else { return };
        match files.iter_mut().find(|file| file.path == path) {
            // Several sections can change one file; the first state and the last one count.
            Some(known) => known.after = after.map(str::to_owned),
            None => files.push(FileVersions { path, before: before.map(str::to_owned), after: after.map(str::to_owned) }),
        }
    };
    for change in delta.changes() {
        for endpoint in change.endpoints().source_first() {
            record(endpoint.path, endpoint.before, endpoint.after);
        }
    }
    (!files.is_empty()).then_some((root, files))
}
