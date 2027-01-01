//! Owns which files of a repository were usually committed together with a given file.
//!
//! This finds counterparts that no reference in the source shows, such as a constant and the
//! schema, script or document that repeats it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;

use serde::Serialize;

use crate::git_path::relative_git_path;
use crate::git_path::repository_root;
use crate::operations::read::read_git_lossy;
use crate::operations::read::spawn_git_read;

pub const MAX_COUPLING_PATHS: usize = 64;
/// A commit that touches more files than this says little about any two of them.
pub const MAX_COMMIT_FILES: usize = 40;
/// Replaying the history of KD4, 61% of the files named at these values were in the next commit too.
/// At 3 commits and half of them it was 33%.
pub const MIN_SHARED_COMMITS: usize = 5;
pub const MIN_SHARE_PERCENT: usize = 70;
const MAX_COMMITS: &str = "2000";
const MAX_PARTNERS: usize = 12;
const LOG_LIMIT: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, Serialize)]
pub struct Partner {
    pub path: String,
    /// In how many of the file's commits it was present.
    pub together: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct Coupling {
    pub path: String,
    /// The commits counted: those that touched the file and few others.
    pub commits: usize,
    /// Strongest first.
    pub partners: Vec<Partner>,
}

/// One answer per path, in order. Paths are relative to the repository. History before a rename does
/// not count.
pub async fn change_coupling(cwd: PathBuf, paths: Vec<String>) -> Result<Vec<Coupling>, String> {
    if paths.is_empty() || paths.len() > MAX_COUPLING_PATHS {
        return Err(format!("change coupling requires 1-{MAX_COUPLING_PATHS} paths"));
    }
    spawn_git_read(move |control| {
        let root = repository_root(&cwd, control)?;
        let paths = paths.iter().map(|path| relative_git_path(path)).collect::<Result<Vec<_>, _>>()?;
        // Each record starts with \x01; --full-diff lists the whole commit, not only these paths.
        let mut args = vec![
            "--literal-pathspecs", "log", "--no-merges", "--no-renames", "--full-diff", "--name-only", "-z",
            "--format=%x01", "-n", MAX_COMMITS, "HEAD", "--",
        ];
        args.extend(paths.iter().map(String::as_str));
        let log = read_git_lossy(&root, &args, LOG_LIMIT, control)?;
        let commits = log
            .split('\x01')
            .map(|record| record.split(['\0', '\n']).filter(|path| !path.is_empty()).collect::<BTreeSet<_>>())
            .filter(|files| (1..=MAX_COMMIT_FILES).contains(&files.len()))
            .collect::<Vec<_>>();
        Ok(paths.into_iter().map(|path| coupling(path, &commits)).collect())
    })
    .await
}

fn coupling(path: String, commits: &[BTreeSet<&str>]) -> Coupling {
    let mut shared = BTreeMap::<&str, usize>::new();
    let mut count = 0;
    for files in commits.iter().filter(|files| files.contains(path.as_str())) {
        count += 1;
        for other in files.iter().filter(|other| **other != path) {
            *shared.entry(other).or_default() += 1;
        }
    }
    let mut partners = shared
        .into_iter()
        .filter(|(_, together)| *together >= MIN_SHARED_COMMITS && together * 100 >= count * MIN_SHARE_PERCENT)
        .map(|(path, together)| Partner { path: path.to_owned(), together })
        .collect::<Vec<_>>();
    partners.sort_by(|left, right| right.together.cmp(&left.together).then_with(|| left.path.cmp(&right.path)));
    partners.truncate(MAX_PARTNERS);
    Coupling { path, commits: count, partners }
}
