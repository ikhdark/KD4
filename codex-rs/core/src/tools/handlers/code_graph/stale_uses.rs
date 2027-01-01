//! After a patch, points out uses elsewhere that the changed declarations no longer fit.

use std::time::Duration;

use codex_apply_patch::AppliedPatchDelta;
use codex_code_graph::index::index_for;
use codex_code_graph::index::is_source;
use codex_code_graph::index::relative;
use codex_code_graph::queries::FileVersions;
use codex_code_graph::queries::stale_uses::StaleUses;
use codex_code_graph::queries::stale_uses::stale_uses;
use serde_json::Value;

use super::on_worker;

/// Diagnostic kind of a changed declaration whose other uses were left behind.
pub(crate) const STALE_USES: &str = "stale_uses";

/// The patch is done already; its receipt does not wait longer than this for a hint.
/// A first index that takes longer is kept, so the next patch finds it ready.
const LIMIT: Duration = Duration::from_secs(3);

/// Declarations reported for one patch. The impact operation lists the rest.
const REPORTED: usize = 6;

const STALE_USES_MESSAGE: &str = "These uses outside the patch still rely on the old declaration. Update them, or ignore this if a later patch will.";

/// Empty unless the patch removed a declaration, changed its parameters or added a struct
/// field, and a use elsewhere does not fit. Finding nothing proves nothing.
pub(crate) async fn stale_use_diagnostics(delta: &AppliedPatchDelta) -> Vec<Value> {
    let Some((root, files)) = versions(delta) else { return Vec::new() };
    let found = on_worker(move |cancelled| stale_uses(&index_for(&root), &files, LIMIT, cancelled));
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
    found.iter().take(REPORTED).filter_map(diagnostic).collect()
}

fn diagnostic(found: &StaleUses) -> Option<Value> {
    let mut row = serde_json::to_value(found).ok()?;
    row["kind"] = STALE_USES.into();
    row["advisory"] = true.into();
    row["message"] = STALE_USES_MESSAGE.into();
    Some(row)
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
