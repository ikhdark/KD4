//! The real name of a session's folder that was opened through a link.

use codex_exec_server::ExecutorFileSystem;
use codex_utils_path_uri::PathUri;

/// Publication opens each folder in turn and refuses links. The link to the folder of the session
/// was there before any patch, and the user chose it, so its target is recorded for approval.
/// A link below it stays refused: a patch must not leave the folder unnoticed.
#[derive(Debug, PartialEq)]
pub(crate) struct OpenedFolder {
    link: PathUri,
    real: PathUri,
}

impl OpenedFolder {
    pub(super) async fn find(fs: &dyn ExecutorFileSystem, cwd: &PathUri) -> Option<Self> {
        if fs.canonicalize(cwd).await.is_ok_and(|real| real == *cwd) {
            return None;
        }
        // Another spelling of the same folder, such as its case, is no link and needs nothing.
        for link in cwd.ancestors() {
            if fs.get_metadata(&link).await.is_ok_and(|entry| entry.is_symlink) {
                let real = fs.canonicalize(&link).await.ok()?;
                return Some(Self { link, real });
            }
        }
        None
    }

    /// The same file without the link, or None for a path outside the folder.
    pub(super) fn on_disk(&self, path: &PathUri) -> Option<PathUri> {
        if !path.starts_with(&self.link) {
            return None;
        }
        let names = path.ancestors().take_while(|part| *part != self.link)
            .map(|part| part.basename()).collect::<Option<Vec<_>>>()?;
        names.iter().rev().try_fold(self.real.clone(), |folder, name| folder.join(name).ok())
    }
}
