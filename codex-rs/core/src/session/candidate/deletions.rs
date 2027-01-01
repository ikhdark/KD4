//! Owns whether a deletion still needs a run: from known consumers or surviving references.

use codex_git_utils::get_git_repo_root;
use codex_git_utils::mentions_any;
use codex_verification::runs::Miss;
use codex_verification::runs::NotRun;
use std::path::Path;

/// The ways in which another file can name this one. Nothing where its files are not named at all.
fn references(path: &Path) -> Option<Vec<String>> {
    let text = |part: Option<&std::ffi::OsStr>| part.map(|part| part.to_string_lossy().into_owned());
    let (name, stem) = (text(path.file_name())?, text(path.file_stem())?);
    // These stand for the folder that they lie in.
    let stem = match stem.as_str() {
        "index" | "__init__" | "mod" => text(path.parent().and_then(Path::file_name))?,
        _ => stem,
    };
    match path.extension().and_then(|extension| extension.to_str()).unwrap_or_default() {
        "go" => return None,
        "c" | "cc" | "cpp" | "cs" | "cxx" | "fs" | "java" | "kt" | "scala" | "swift" => return Some(vec![stem]),
        _ => {}
    }
    let quoted = ["/#'", "/#\"", "/#`", "'#'", "\"#\""];
    let imported = ["import #", "from #", "from .#", ".# import", "import-module #", "mod #"];
    let forms = quoted.into_iter().chain(imported).map(|form| form.replace('#', &stem));
    Some(std::iter::once(name).chain(forms).collect())
}

pub(super) async fn without_unused_deletions(files: Vec<NotRun>) -> Vec<NotRun> {
    let mut kept = Vec::new();
    for file in files {
        let path = &file.edit.path;
        // Removing the import from its consumer does not erase an observed relationship.
        let observed = file.edit.is_script_deletion() && file.nearest.as_ref().is_some_and(|(_, miss)| *miss != Miss::Unseen);
        let is_named = match (get_git_repo_root(path), references(path)) {
            _ if observed => true,
            (Some(root), Some(references)) if file.edit.deleted => mentions_any(root, references).await.unwrap_or(true),
            _ => true,
        };
        if is_named {
            kept.push(file);
        }
    }
    kept
}
