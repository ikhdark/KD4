use std::ffi::OsString;
use std::path::Path;

use crate::GitToolingError;
use crate::operations::GitCommandControl;
use crate::operations::ensure_git_repository_with_control;
use crate::operations::resolve_head_with_control;
use crate::operations::resolve_repository_root_with_control;
use crate::operations::run_git_for_stdout;
use crate::operations::run_git_for_stdout_with_control;

/// Returns the merge-base commit between `HEAD` and the latest version between local
/// and remote of the provided branch, if both exist.
///
/// The function mirrors `git merge-base HEAD <branch>` but returns `Ok(None)` when
/// the repository has no `HEAD` yet or when the branch cannot be resolved.
/// A missing or unusable upstream falls back to the local branch. Any other
/// Git failure, including a failed local/upstream comparison, is returned
/// rather than reported as absence.
pub fn merge_base_with_head(
    repo_path: &Path,
    branch: &str,
) -> Result<Option<String>, GitToolingError> {
    let control = GitCommandControl::new();
    ensure_git_repository_with_control(repo_path, &control)?;
    let repo_root = resolve_repository_root_with_control(repo_path, &control)?;
    let head = resolve_head_with_control(&repo_root, &control)?;
    merge_base_with_resolved_head(&repo_root, head.as_deref(), branch, &control)
}

/// Use the repository and HEAD already resolved by this operation, not a
/// potentially different HEAD discovered by another Git invocation.
pub(crate) fn merge_base_with_resolved_head(
    repo_root: &Path,
    head: Option<&str>,
    branch: &str,
    control: &GitCommandControl,
) -> Result<Option<String>, GitToolingError> {
    control.check()?;
    let Some(head) = head else {
        return Ok(None);
    };
    let Some(branch_ref) = resolve_branch_ref(repo_root, branch, control)? else {
        return Ok(None);
    };

    let preferred_ref =
        if let Some(upstream) = resolve_upstream_if_remote_ahead(repo_root, branch, control)? {
            resolve_branch_ref(repo_root, &upstream, control)?.unwrap_or(branch_ref)
        } else {
            branch_ref
        };

    let merge_base = run_git_for_stdout_with_control(
        repo_root,
        ["merge-base", head, &preferred_ref],
        /*env*/ None,
        control,
    )?;

    Ok(Some(merge_base))
}

/// Resolve only commit objects, rejecting options, missing revisions, trees and blobs.
pub fn resolve_commit(repo_root: &Path, revision: &str) -> Result<String, GitToolingError> {
    run_git_for_stdout(
        repo_root,
        [
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{revision}^{{commit}}"),
        ],
        None,
    )
}

fn resolve_branch_ref(
    repo_root: &Path,
    branch: &str,
    control: &GitCommandControl,
) -> Result<Option<String>, GitToolingError> {
    // `--quiet` makes a name that does not resolve exit with status 1, leaving
    // 128 for fatal failures that must not be reported as an absent branch.
    let rev = run_git_for_stdout_with_control(
        repo_root,
        vec![
            OsString::from("rev-parse"),
            OsString::from("--verify"),
            OsString::from("--quiet"),
            OsString::from(branch),
        ],
        /*env*/ None,
        control,
    );

    match rev {
        Ok(rev) => Ok(Some(rev)),
        Err(GitToolingError::GitCommand { status, .. }) if status.code() == Some(1) => Ok(None),
        Err(other) => Err(other),
    }
}

fn resolve_upstream_if_remote_ahead(
    repo_root: &Path,
    branch: &str,
    control: &GitCommandControl,
) -> Result<Option<String>, GitToolingError> {
    let upstream = match run_git_for_stdout_with_control(
        repo_root,
        vec![
            OsString::from("rev-parse"),
            OsString::from("--abbrev-ref"),
            OsString::from("--symbolic-full-name"),
            OsString::from(format!("{branch}@{{upstream}}")),
        ],
        /*env*/ None,
        control,
    ) {
        Ok(name) => {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            trimmed.to_string()
        }
        Err(GitToolingError::GitCommand { .. }) => return Ok(None),
        Err(other) => return Err(other),
    };

    let counts = match run_git_for_stdout_with_control(
        repo_root,
        vec![
            OsString::from("rev-list"),
            OsString::from("--left-right"),
            OsString::from("--count"),
            OsString::from(format!("{branch}...{upstream}")),
        ],
        /*env*/ None,
        control,
    ) {
        Ok(counts) => counts,
        // Both operands resolved above, so a failed comparison is a Git failure
        // and not evidence that the upstream is absent or not ahead.
        Err(other) => return Err(other),
    };

    let mut parts = counts.split_whitespace();
    let _left: i64 = parts.next().unwrap_or("0").parse().unwrap_or(0);
    let right: i64 = parts.next().unwrap_or("0").parse().unwrap_or(0);

    if right > 0 {
        Ok(Some(upstream))
    } else {
        Ok(None)
    }
}

