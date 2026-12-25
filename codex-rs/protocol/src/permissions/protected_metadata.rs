//! Finds the repository metadata that stays read-only.

use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::Read;
use std::io;

use codex_utils_absolute_path::AbsolutePathBuf;
use tracing::error;

const GITDIR_POINTER_TOO_LARGE: &str = "gitdir pointer exceeds 1 MiB";

const PROTECTED_METADATA_GIT_PATH_NAME: &str = ".git";

const PROTECTED_METADATA_AGENTS_PATH_NAME: &str = ".agents";

const PROTECTED_METADATA_CODEX_PATH_NAME: &str = ".codex";

/// Top-level workspace metadata paths that stay protected under writable roots.
pub const PROTECTED_METADATA_PATH_NAMES: &[&str] = &[
    PROTECTED_METADATA_GIT_PATH_NAME,
    PROTECTED_METADATA_AGENTS_PATH_NAME,
    PROTECTED_METADATA_CODEX_PATH_NAME,
];

pub(super) fn dedup_absolute_paths(paths: Vec<AbsolutePathBuf>) -> Vec<AbsolutePathBuf> {
    let mut deduped = Vec::with_capacity(paths.len());
    let mut seen = HashSet::new();
    for path in paths {
        if seen.insert(path.to_path_buf()) {
            deduped.push(path);
        }
    }
    deduped
}

// Cache metadata only within the owning policy preparation pass. Do not reuse
// the result across calls where the pointer or its target may have changed.
#[derive(Default)]
pub(crate) struct GitdirCache {
    pointers: HashMap<AbsolutePathBuf, Option<AbsolutePathBuf>>,
}

impl GitdirCache {
    pub(crate) fn default_read_only_subpaths(
        &mut self,
        writable_root: &AbsolutePathBuf,
        protect_missing_dot_codex: bool,
    ) -> Vec<AbsolutePathBuf> {
        let mut subpaths: Vec<AbsolutePathBuf> = Vec::new();
        let top_level_git = writable_root.join(PROTECTED_METADATA_GIT_PATH_NAME);
        // This applies to typical repos (directory .git), worktrees/submodules
        // (file .git with gitdir pointer), and bare repos when the gitdir is the
        // writable root itself.
        let top_level_git_is_file = top_level_git.as_path().is_file();
        let top_level_git_is_dir = top_level_git.as_path().is_dir();
        let should_protect_top_level = top_level_git_is_dir || top_level_git_is_file;
        if should_protect_top_level {
            if top_level_git_is_file
                && let Some(gitdir) = self
                    .pointers
                    .entry(top_level_git.clone())
                    .or_insert_with(|| resolve_gitdir_from_file(&top_level_git))
            {
                subpaths.push(gitdir.clone());
            }
            subpaths.push(top_level_git);
        }

        let top_level_agents = writable_root.join(PROTECTED_METADATA_AGENTS_PATH_NAME);
        if top_level_agents.as_path().is_dir() {
            subpaths.push(top_level_agents);
        }

        // Keep top-level project metadata under .codex read-only to the agent by
        // default. For the workspace root itself, protect it even before the
        // directory exists so first-time creation still goes through the
        // protected-path approval flow.
        let top_level_codex = writable_root.join(PROTECTED_METADATA_CODEX_PATH_NAME);
        if protect_missing_dot_codex || top_level_codex.as_path().is_dir() {
            subpaths.push(top_level_codex);
        }

        dedup_absolute_paths(subpaths)
    }
}

// Git's read_gitfile_gently accepts pointers up to (and including) 1 MiB.
const MAX_GITFILE_SIZE: u64 = 1024 * 1024;

fn resolve_gitdir_from_file(dot_git: &AbsolutePathBuf) -> Option<AbsolutePathBuf> {
    let read_pointer = || -> io::Result<_> {
        let file = std::fs::File::open(dot_git.as_path())?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a regular file",
            ));
        }
        if metadata.len() > MAX_GITFILE_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                GITDIR_POINTER_TOO_LARGE,
            ));
        }
        let mut contents = Vec::new();
        // Bound the read even if the file grows after the metadata check.
        file.take(MAX_GITFILE_SIZE + 1).read_to_end(&mut contents)?;
        if contents.len() as u64 > MAX_GITFILE_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                GITDIR_POINTER_TOO_LARGE,
            ));
        }
        Ok(contents)
    };
    let contents = match read_pointer() {
        Ok(contents) => contents,
        Err(err) => {
            error!(
                target: super::LOG_TARGET, "Failed to read {path} for gitdir pointer: {err}",
                path = dot_git.as_path().display()
            );
            return None;
        }
    };

    // Match Git's delimiter and strip only the CR/LF terminator. Spaces (and
    // non-Unicode bytes on Unix) are part of the target path.
    let mut path_bytes = contents.as_slice();
    while let Some((b'\n' | b'\r', rest)) = path_bytes.split_last() {
        path_bytes = rest;
    }
    let Some(path_bytes) = path_bytes.strip_prefix(b"gitdir: ") else {
        error!(
            target: super::LOG_TARGET, "Expected {path} to contain a gitdir pointer, but it did not match `gitdir: <path>`.",
            path = dot_git.as_path().display()
        );
        return None;
    };
    if path_bytes.is_empty() || path_bytes.contains(&0) {
        error!(
            target: super::LOG_TARGET, "Expected {path} to contain a nonempty gitdir path without NUL bytes.",
            path = dot_git.as_path().display()
        );
        return None;
    }
    #[cfg(unix)]
    let gitdir_raw = {
        use std::os::unix::ffi::OsStrExt;
        OsStr::from_bytes(path_bytes)
    };
    #[cfg(not(unix))]
    let gitdir_raw = match std::str::from_utf8(path_bytes) {
        Ok(path) => OsStr::new(path),
        Err(err) => {
            error!(
                target: super::LOG_TARGET, "Invalid gitdir path encoding in {path}: {err}",
                path = dot_git.as_path().display()
            );
            return None;
        }
    };
    let base = dot_git.as_path().parent()?;
    let gitdir_path = AbsolutePathBuf::resolve_literal_path_against_base(gitdir_raw, base);
    if !gitdir_path.as_path().exists() {
        error!(
            target: super::LOG_TARGET, "Resolved gitdir path {path} does not exist.",
            path = gitdir_path.as_path().display()
        );
        return None;
    }
    Some(gitdir_path)
}
