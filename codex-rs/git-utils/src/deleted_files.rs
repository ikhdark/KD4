//! Owns which files of a repository commits have deleted for good.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;

use crate::git_path::repository_root;
use crate::operations::read::read_git;
use crate::operations::read::read_git_lossy;
use crate::operations::read::spawn_git_read;

const LISTING_LIMIT: usize = 64 * 1024 * 1024;

/// The files that one commit deleted from one folder: usually a feature or a part of one.
#[derive(Clone, Debug)]
pub struct DeletedFiles {
    pub commit_oid: String,
    /// Of the commit, as `YYYY-MM-DD`.
    pub date: String,
    pub subject: String,
    /// Relative to the repository, with `/`. Empty for its root.
    pub folder: String,
    pub names: Vec<String>,
}

fn split_path(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// The newest commit first. A file whose name is tracked anywhere now was moved or came back, so it
/// is not listed.
pub async fn deleted_files(cwd: PathBuf) -> Result<Vec<DeletedFiles>, String> {
    spawn_git_read(move |control| {
        let root = repository_root(&cwd, control)?;
        let tracked = read_git(&root, &["ls-files", "-z", "--cached"], LISTING_LIMIT, control)?;
        let tracked = tracked.split_terminator('\0').map(|path| split_path(path).1).collect::<BTreeSet<_>>();
        // Each record starts with \x01, and \x02 ends the subject.
        let args = [
            "log", "--no-renames", "--diff-filter=D", "--name-only", "-z", "--date=short",
            "--format=%x01%H %cd %s%x02", "HEAD", "--",
        ];
        let log = read_git_lossy(&root, &args, LISTING_LIMIT, control)?;
        let mut deleted = Vec::new();
        for record in log.split('\x01') {
            let Some((head, paths)) = record.split_once('\x02') else { continue };
            let mut head = head.splitn(3, ' ');
            let (Some(commit_oid), Some(date)) = (head.next(), head.next()) else { continue };
            let subject = head.next().unwrap_or_default();
            let mut folders = BTreeMap::<&str, Vec<String>>::new();
            for path in paths.split(['\0', '\n']).filter(|path| !path.is_empty()) {
                let (folder, name) = split_path(path);
                if !tracked.contains(name) {
                    folders.entry(folder).or_default().push(name.to_owned());
                }
            }
            deleted.extend(folders.into_iter().map(|(folder, names)| DeletedFiles {
                commit_oid: commit_oid.to_owned(),
                date: date.to_owned(),
                subject: subject.to_owned(),
                folder: folder.to_owned(),
                names,
            }));
        }
        Ok(deleted)
    })
    .await
}
