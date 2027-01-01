//! Reads the changed source files of the checkout in both versions.

use std::io::ErrorKind;
use std::path::Path;

use codex_code_graph::index::is_source;
use codex_code_graph::queries::ChangedFiles;
use codex_code_graph::queries::FileVersions;
use codex_code_graph::queries::in_path;
use serde_json::Value;

pub(super) struct Changes {
    pub(super) changed: ChangedFiles,
    commit_oid: String,
    /// More files changed than were compared.
    truncated: bool,
    /// Requested paths without any change below them, mistyped ones included.
    paths_without_changes: Vec<String>,
}

const OUTSIDE_REPOSITORY: &str =
    "root is not the root of a Git repository, so there is no change to compare; pass symbols instead";

/// Working tree against `base`, limited to source files below `paths`. Paths are relative to `root`.
pub(super) async fn since(root: &Path, base: Option<String>, paths: &[String]) -> Result<Changes, String> {
    let wanted = {
        let paths = paths.to_vec();
        move |path: &str| is_source(path) && (paths.is_empty() || paths.iter().any(|folder| in_path(path, folder)))
    };
    let found = codex_git_utils::working_changes(root.to_path_buf(), base, wanted).await?;
    if dunce::canonicalize(&found.repository_root).ok() != dunce::canonicalize(root).ok() {
        return Err(OUTSIDE_REPOSITORY.into());
    }
    let listed = |folder: &String| {
        found.files.iter().map(|file| &file.path).chain(&found.not_text).any(|path| in_path(path, folder))
    };
    let paths_without_changes = paths.iter().filter(|folder| !listed(folder)).cloned().collect();
    let mut changed = ChangedFiles { files: Vec::new(), unreadable: found.not_text };
    for file in found.files {
        let after = match std::fs::read_to_string(root.join(&file.path)) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            // A locked or re-encoded file still exists: its symbols are not gone.
            Err(_) => {
                changed.unreadable.push(file.path);
                continue;
            }
        };
        changed.files.push(FileVersions { path: file.path, before: file.committed, after });
    }
    Ok(Changes { changed, commit_oid: found.commit_oid, truncated: found.truncated, paths_without_changes })
}

impl Changes {
    /// Say in an answer what was compared.
    pub(super) fn describe(self, answer: &mut Value) {
        answer["compared_with"] = self.commit_oid.into();
        answer["changed_files"] = (self.changed.files.len() + self.changed.unreadable.len()).into();
        if self.truncated {
            answer["changed_files_truncated"] = true.into();
        }
        if !self.paths_without_changes.is_empty() {
            answer["paths_without_changes"] = self.paths_without_changes.into();
        }
    }
}