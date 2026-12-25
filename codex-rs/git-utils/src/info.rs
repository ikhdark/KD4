//! Collecting Git identity metadata (HEAD, branch, origin and the repository's common and worktree directories) for a checkout.

mod command;
mod default_branch;
mod remote_diff;
mod remote_url;
mod remotes;
mod repository_root;
mod trust_root;

use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;

use tokio::time::Duration as TokioDuration;
use tokio::time::timeout;

use crate::GitSha;
pub(crate) use command::is_dubious_ownership_stderr;
use command::run_git_command_with_timeout;
pub use codex_protocol::protocol::GitInfo;
pub use remote_diff::GitDiffToRemote;
pub use remote_diff::git_diff_to_remote_result;
pub use remote_url::canonicalize_git_remote_url;
pub use remotes::get_git_remote_urls_assume_git_repo;
pub use remotes::get_git_remote_urls_result;
pub use repository_root::get_git_repo_root;
pub use repository_root::get_git_repo_root_with_fs;
pub use trust_root::resolve_root_git_project_for_trust;
pub use trust_root::resolve_root_git_project_for_trust_from_checkout;
use default_branch::get_default_branch;
use remotes::get_git_remotes;

/// Timeout for git commands to prevent freezing on large repositories
const GIT_COMMAND_TIMEOUT: TokioDuration = TokioDuration::from_secs(5);
const GIT_REMOTE_WORKFLOW_TIMEOUT: TokioDuration = TokioDuration::from_secs(30);

/// Confirmed, runtime-only repository identity plus stable Git metadata.
/// Mutable worktree, index, and untracked-file observations stay external.
#[derive(Clone, Debug)]
pub struct RepositoryContext {
    pub repo_root: PathBuf,
    pub common_dir: PathBuf,
    pub worktree_git_dir: PathBuf,
    pub git_info: GitInfo,
}

/// Collect git repository information from the given working directory using command-line git.
/// Returns None if no git repository is found or if git operations fail.
/// Uses timeouts to prevent freezing on large repositories.
/// All git commands (except the initial repo check) run in parallel for better performance.
pub async fn collect_git_info(cwd: &Path) -> Option<GitInfo> {
    // Check if we're in a git repository first
    let is_git_repo = run_git_command_with_timeout(&["rev-parse", "--git-dir"], cwd)
        .await?
        .status
        .success();

    if !is_git_repo {
        return None;
    }

    Some(collect_git_info_assume_git_repo(cwd).await)
}

/// Discover a small repository context for callers that naturally own it.
/// Standalone callers should continue to use [`collect_git_info`].
pub async fn discover_repository_context(cwd: &Path) -> Option<RepositoryContext> {
    // Avoid starting Git outside a checkout; inspection ignores inherited
    // repository-routing variables, including GIT_DIR.
    get_git_repo_root(cwd)?;
    let output = run_git_command_with_timeout(
        &[
            "rev-parse",
            "--show-toplevel",
            "--git-common-dir",
            "--git-dir",
        ],
        cwd,
    )
    .await?;
    if !output.status.success() {
        return None;
    }
    // Git writes raw path bytes with a newline delimiter. Keep the common
    // one-process query; paths containing newlines require separate records.
    let paths = output
        .stdout
        .split_inclusive(|byte| *byte == b'\n')
        .map(parse_git_path_record)
        .collect::<Option<Vec<_>>>();
    let (repo_root, common_dir, worktree_git_dir) = match paths.as_deref() {
        Some([root, common, worktree]) => (root.clone(), common.clone(), worktree.clone()),
        _ => {
            let (root, common, worktree) = tokio::join!(
                read_git_identity_path(cwd, "--show-toplevel"),
                read_git_identity_path(cwd, "--git-common-dir"),
                read_git_identity_path(cwd, "--git-dir"),
            );
            (root?, common?, worktree?)
        }
    };
    let native_cwd = cwd.to_path_buf();
    let (repo_root, common_dir, worktree_git_dir) = tokio::task::spawn_blocking(move || {
        Some((
            resolve_git_identity_path(&native_cwd, repo_root)?,
            resolve_git_identity_path(&native_cwd, common_dir)?,
            resolve_git_identity_path(&native_cwd, worktree_git_dir)?,
        ))
    })
    .await
    .ok()??;

    Some(RepositoryContext {
        repo_root,
        common_dir,
        worktree_git_dir,
        git_info: collect_git_info_assume_git_repo(cwd).await,
    })
}

async fn read_git_identity_path(cwd: &Path, flag: &str) -> Option<PathBuf> {
    let output = run_git_command_with_timeout(&["rev-parse", flag], cwd).await?;
    output.status.success().then_some(())?;
    parse_git_path_record(&output.stdout)
}

fn parse_git_path_record(output: &[u8]) -> Option<PathBuf> {
    let path = output.strip_suffix(b"\n")?;
    #[cfg(windows)]
    let path = path.strip_suffix(b"\r").unwrap_or(path);
    if path.is_empty() {
        return None;
    }
    os_string_from_git_bytes(path).map(PathBuf::from)
}

fn resolve_git_identity_path(cwd: &Path, path: PathBuf) -> Option<PathBuf> {
    let path = if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    };
    path.canonicalize().ok()
}

/// Collect Git metadata when repository membership has already been established.
pub async fn collect_git_info_assume_git_repo(cwd: &Path) -> GitInfo {
    let (head_result, url_result) = tokio::join!(
        run_git_command_with_timeout(&["rev-parse", "HEAD", "--abbrev-ref", "HEAD"], cwd),
        run_git_command_with_timeout(&["remote", "get-url", "origin"], cwd)
    );

    let mut git_info = GitInfo {
        commit_hash: None,
        branch: None,
        repository_url: None,
    };

    // `rev-parse` prints one line per argument, preserving the previous
    // detached-HEAD marker while avoiding a second process.
    if let Some(output) = head_result
        && output.status.success()
        && let Ok(stdout) = String::from_utf8(output.stdout)
    {
        let mut lines = stdout.lines();
        if let (Some(hash), Some(branch)) = (lines.next(), lines.next()) {
            git_info.commit_hash = Some(GitSha::new(hash.trim()));
            let branch = branch.trim();
            if branch != "HEAD" {
                git_info.branch = Some(branch.to_string());
            }
        }
    }

    if git_info.commit_hash.is_none()
        && let Some(branch) = unborn_branch_name(cwd, crate::historical::strip_git_line_ending).await
    {
        git_info.branch = Some(branch);
    }

    // Process repository URL
    if let Some(output) = url_result
        && output.status.success()
        && let Ok(url) = String::from_utf8(output.stdout)
    {
        git_info.repository_url = Some(url.trim().to_string());
    }

    git_info
}

// A quiet lookup alone cannot prove absence. Confirm that HEAD names a
// branch whose ref really does not exist, using the caller's record framing.
async fn unborn_branch_name(cwd: &Path, parse: fn(&str) -> &str) -> Option<String> {
    let output = run_git_command_with_timeout(&["symbolic-ref", "--quiet", "HEAD"], cwd).await?;
    if !output.status.success() {
        return None;
    }
    let reference = String::from_utf8(output.stdout).ok()?;
    let reference = parse(&reference);
    let branch = reference.strip_prefix("refs/heads/")?;
    let existence = run_git_command_with_timeout(
        &["show-ref", "--verify", "--quiet", reference], cwd,
    ).await?;
    (existence.status.code() == Some(1) && existence.stderr.is_empty())
        .then(|| branch.to_owned())
}

/// Distinguishes an unborn HEAD from command, decoding, and timeout failures.
pub async fn get_head_commit_hash_result(cwd: &Path) -> std::io::Result<Option<GitSha>> {
    let output = run_git_command_with_timeout(&["rev-parse", "--verify", "--quiet", "HEAD"], cwd)
        .await
        .ok_or_else(|| std::io::Error::other("Git HEAD query failed or timed out"))?;
    if !output.status.success() {
        if output.status.code() == Some(1)
            && output.stdout.is_empty()
            && output.stderr.is_empty()
            && unborn_branch_name(cwd, str::trim).await.is_some()
        {
            return Ok(None);
        }
        return Err(std::io::Error::other("Git HEAD query failed"));
    }
    let stdout = String::from_utf8(output.stdout).map_err(std::io::Error::other)?;
    let hash = stdout.trim();
    if !crate::historical::valid_oid(hash) {
        return Err(std::io::Error::other("invalid Git HEAD hash"));
    }
    Ok(Some(GitSha::new(hash)))
}

pub async fn get_has_changes(cwd: &Path) -> Option<bool> {
    timeout(GIT_COMMAND_TIMEOUT, crate::status::has_changes(cwd.to_path_buf()))
        .await
        .ok()?
        .ok()
}

fn os_string_from_git_bytes(bytes: &[u8]) -> Option<OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(std::ffi::OsStr::from_bytes(bytes).to_os_string())
    }
    #[cfg(not(unix))]
    {
        str::from_utf8(bytes).ok().map(OsString::from)
    }
}
