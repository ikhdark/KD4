//! Reading one file as it existed at a resolved revision, with the result type for that read.

use std::path::PathBuf;

pub(crate) use crate::git_path::path_from_git_bytes;
pub(crate) use crate::git_path::relative_git_path;
pub(crate) use crate::git_path::relative_git_paths;
pub(crate) use crate::operations::read::git_diagnostic;
pub(crate) use crate::operations::read::read_git;
pub(crate) use crate::operations::read::read_git_command;
pub(crate) use crate::operations::read::spawn_git_read;
pub(crate) use crate::operations::read::strip_git_line_ending;
pub(crate) use crate::revision::read_raw_commit_parents;
use crate::revision::resolve_read_revision;
pub(crate) use crate::revision::valid_oid;
pub(crate) use crate::revision::valid_sha256;
pub(crate) use crate::worktree_mode::track_worktree_file_mode;
pub(crate) use crate::worktree_mode::worktree_is_executable;

pub(crate) const PATH_MISSING_AT_COMMIT: &str = "path is missing at the resolved commit";

/// Exact, unfiltered blob bytes and their immutable repository identities.
pub struct HistoricalFile {
    pub repository_root: PathBuf,
    pub path: String,
    pub commit_oid: String,
    pub blob_oid: String,
    pub contents: String,
}

/// Resolve a revision once; all subsequent lookups use immutable object IDs.
/// Reuses the bounded Git process/Job owner; dropping this future cancels it.
pub async fn read_historical_file(
    cwd: PathBuf,
    path: String,
    revision: String,
    max_bytes: usize,
) -> Result<HistoricalFile, String> {
    spawn_git_read(move |control| {
        let path = relative_git_path(&path)?;
        let run = |dir: &std::path::Path, args: &[&str], limit: usize| -> Result<String, String> {
            read_git(dir, args, limit, control)
        };
        let root = run(&cwd, &["rev-parse", "--show-toplevel"], 32 * 1024)?;
        let repository_root = PathBuf::from(strip_git_line_ending(&root));
        let commit_oid = resolve_read_revision(&repository_root, &revision, control)?;
        let entry = run(&repository_root, &[
            "--literal-pathspecs", "ls-tree", "-l", "-z", &commit_oid, "--", &path,
        ], 32 * 1024)?;
        if entry.is_empty() {
            return Err(PATH_MISSING_AT_COMMIT.into());
        }
        let (header, name) = entry.strip_suffix('\0')
            .filter(|entry| !entry.contains('\0'))
            .and_then(|entry| entry.split_once('\t'))
            .ok_or("invalid Git tree entry framing for historical read")?;
        let fields = header.split_ascii_whitespace().collect::<Vec<_>>();
        if name != path || fields.len() != 4 || !matches!(fields[0], "100644" | "100755") || fields[1] != "blob" || !valid_oid(fields[2]) {
            return Err("historical read requires one regular file, not a tree, symlink or submodule".into());
        }
        let blob_oid = fields[2].to_string();
        let size = fields[3].parse::<usize>().map_err(|_| "invalid Git blob size")?;
        if size > max_bytes {
            return Err(format!("historical blob exceeds the {max_bytes}-byte read limit"));
        }
        let contents = run(&repository_root, &["cat-file", "blob", &blob_oid], max_bytes)?;
        if contents.len() != size {
            return Err("Git blob size changed during capture".into());
        }
        Ok(HistoricalFile { repository_root, path, commit_oid, blob_oid, contents })
    }).await
}
