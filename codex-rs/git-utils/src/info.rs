mod command;
mod remote_diff;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;

use codex_file_system::ExecutorFileSystem;
use codex_file_system::FindUpErrorPolicy;
use codex_file_system::find_nearest_native_ancestor_with_markers;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde::Serialize;
use tokio::time::Duration as TokioDuration;
use tokio::time::timeout;

use crate::GitSha;
pub(crate) use command::is_dubious_ownership_stderr;
use command::run_git_command_with_timeout;
pub use codex_protocol::protocol::GitInfo;
pub use remote_diff::GitDiffToRemote;
pub use remote_diff::git_diff_to_remote;
pub use remote_diff::git_diff_to_remote_result;

/// Return `true` if the project folder specified by the `Config` is inside a
/// Git repository.
///
/// The check walks up the directory hierarchy looking for a `.git` file or
/// directory (note `.git` can be a file that contains a `gitdir` entry). This
/// approach does **not** require the `git` binary or the `git2` crate and is
/// therefore fairly lightweight.
///
/// Linked worktrees are detected through their `.git` file and return the
/// checkout root, not the main repository's root.
pub fn get_git_repo_root(base_dir: &Path) -> Option<PathBuf> {
    let base = if base_dir.is_dir() {
        base_dir
    } else {
        base_dir.parent()?
    };
    find_ancestor_git_entry(base)
}

/// Return the repository root for `cwd` using the provided filesystem.
///
/// This mirrors [`get_git_repo_root`] for local paths, but works when `cwd`
/// only exists inside a selected remote environment.
pub async fn get_git_repo_root_with_fs(
    fs: &dyn ExecutorFileSystem,
    cwd: &AbsolutePathBuf,
) -> Option<AbsolutePathBuf> {
    let cwd_uri = PathUri::from_abs_path(cwd);
    let base = match fs.get_metadata(&cwd_uri, /*sandbox*/ None).await {
        Ok(metadata) if metadata.is_directory => cwd.clone(),
        _ => cwd.parent()?,
    };
    find_nearest_native_ancestor_with_markers(
        fs,
        &base,
        vec![".git".to_string()],
        FindUpErrorPolicy::Ignore,
        /*sandbox*/ None,
    )
    .await
    .ok()?
}

/// Timeout for git commands to prevent freezing on large repositories
const GIT_COMMAND_TIMEOUT: TokioDuration = TokioDuration::from_secs(5);
const GIT_REMOTE_WORKFLOW_TIMEOUT: TokioDuration = TokioDuration::from_secs(30);
const MAX_RECENT_COMMITS: usize = 1_000;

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
        && let Some(branch) = unborn_branch_name(cwd).await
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

async fn unborn_branch_name(cwd: &Path) -> Option<String> {
    let output = run_git_command_with_timeout(&["symbolic-ref", "--quiet", "HEAD"], cwd).await?;
    if !output.status.success() {
        return None;
    }
    let reference = String::from_utf8(output.stdout).ok()?;
    let reference = crate::historical::strip_git_line_ending(&reference);
    let branch = reference.strip_prefix("refs/heads/")?;
    let existence = run_git_command_with_timeout(
        &["show-ref", "--verify", "--quiet", reference], cwd,
    ).await?;
    (existence.status.code() == Some(1) && existence.stderr.is_empty())
        .then(|| branch.to_owned())
}

/// Collect fetch remotes in a multi-root-friendly format: {"origin": "https://..."},
/// without checking whether `cwd` is in a git repo.
pub async fn get_git_remote_urls_assume_git_repo(cwd: &Path) -> Option<BTreeMap<String, String>> {
    get_git_remote_urls_result(cwd).await.ok().flatten()
}

/// Distinguishes a successful empty remote list from an unavailable observation.
pub async fn get_git_remote_urls_result(
    cwd: &Path,
) -> std::io::Result<Option<BTreeMap<String, String>>> {
    let output = run_git_command_with_timeout(&["remote", "-v"], cwd)
        .await
        .ok_or_else(|| std::io::Error::other("Git remote query failed or timed out"))?;
    if !output.status.success() {
        return Err(std::io::Error::other("Git remote query failed"));
    }
    let stdout = String::from_utf8(output.stdout).map_err(std::io::Error::other)?;
    let remotes = parse_git_remote_urls(stdout.as_str());
    if remotes.is_none() && !stdout.trim().is_empty() {
        return Err(std::io::Error::other("invalid Git remote list"));
    }
    Ok(remotes)
}

/// Return the current HEAD commit hash without checking whether `cwd` is in a git repo.
pub async fn get_head_commit_hash(cwd: &Path) -> Option<GitSha> {
    get_head_commit_hash_result(cwd).await.ok().flatten()
}

/// Distinguishes an unborn HEAD from command, decoding, and timeout failures.
pub async fn get_head_commit_hash_result(cwd: &Path) -> std::io::Result<Option<GitSha>> {
    let output = run_git_command_with_timeout(&["rev-parse", "--verify", "--quiet", "HEAD"], cwd)
        .await
        .ok_or_else(|| std::io::Error::other("Git HEAD query failed or timed out"))?;
    if !output.status.success() {
        if output.status.code() == Some(1) && output.stdout.is_empty() && output.stderr.is_empty() {
            // A quiet lookup alone cannot prove absence. Confirm that HEAD
            // names a branch whose ref really does not exist.
            if let Some(symbolic) =
                run_git_command_with_timeout(&["symbolic-ref", "--quiet", "HEAD"], cwd).await
                && symbolic.status.success()
                && let Ok(reference) = std::str::from_utf8(&symbolic.stdout)
                && reference.trim().starts_with("refs/heads/")
                && let Some(missing) = run_git_command_with_timeout(
                    &["show-ref", "--verify", "--quiet", reference.trim()],
                    cwd,
                )
                .await
                && missing.status.code() == Some(1)
                && missing.stderr.is_empty()
            {
                return Ok(None);
            }
        }
        return Err(std::io::Error::other("Git HEAD query failed"));
    }
    let stdout = String::from_utf8(output.stdout).map_err(std::io::Error::other)?;
    let hash = stdout.trim();
    if !matches!(hash.len(), 40 | 64) || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(std::io::Error::other("invalid Git HEAD hash"));
    }
    Ok(Some(GitSha::new(hash)))
}

pub fn canonicalize_git_remote_url(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/');
    if url.is_empty() {
        return None;
    }

    if let Some((scheme, rest)) = url.split_once("://") {
        return canonicalize_git_url_like_remote(scheme, rest);
    }

    if let Some((host_part, path)) = parse_scp_like_remote(url) {
        return canonicalize_git_remote_host_path(host_part, path, /*default_port*/ None);
    }

    let (host_part, path) = url.split_once('/')?;
    canonicalize_git_remote_host_path(host_part, path, /*default_port*/ None)
}

fn canonicalize_git_url_like_remote(scheme: &str, rest: &str) -> Option<String> {
    let default_port = match scheme {
        "git" => Some("9418"),
        "http" => Some("80"),
        "https" => Some("443"),
        "ssh" => Some("22"),
        _ => return None,
    };

    let rest = rest
        .find(['?', '#'])
        .map_or(rest, |suffix_index| &rest[..suffix_index]);
    let (host_part, path) = rest.split_once('/')?;
    canonicalize_git_remote_host_path(host_part, path, default_port)
}

fn parse_scp_like_remote(remote: &str) -> Option<(&str, &str)> {
    let head = remote.split('/').next()?;
    let host = head.rsplit_once('@').map_or(head, |(_, host)| host);
    let separator = if let Some(bracketed) = host.strip_prefix('[') {
        let closing = bracketed.find(']')? + 1;
        if host.as_bytes().get(closing + 1) != Some(&b':') {
            return None;
        }
        head.len() - host.len() + closing + 1
    } else {
        head.find(':')?
    };
    let (host_part, path) = (&remote[..separator], &remote[separator + 1..]);
    (!host_part.is_empty() && !path.is_empty()).then_some((host_part, path))
}

fn canonicalize_git_remote_host_path(
    host_part: &str,
    path: &str,
    default_port: Option<&str>,
) -> Option<String> {
    let host = normalize_remote_host(
        host_part
            .rsplit_once('@')
            .map_or(host_part, |(_, host)| host)
            .trim()
            .trim_end_matches('/'),
        default_port,
    );
    if host.is_empty() {
        return None;
    }

    let path = trim_git_suffix(path.trim().trim_matches('/'));
    let components = path
        .split('/')
        .filter(|component| !component.is_empty())
        .collect::<Vec<_>>();
    let [owner, repo, ..] = components.as_slice() else {
        return None;
    };
    if matches!((*owner, *repo), ("." | "..", _) | (_, "." | "..")) {
        return None;
    }
    let path = components.join("/");

    if host == "github.com" {
        Some(format!("{host}/{}", path.to_ascii_lowercase()))
    } else {
        Some(format!("{host}/{path}"))
    }
}

fn normalize_remote_host(host: &str, default_port: Option<&str>) -> String {
    let host = host.to_ascii_lowercase();
    if let Some(default_port) = default_port
        && let Some((host_without_port, port)) = host.rsplit_once(':')
        && port == default_port
    {
        return host_without_port.to_string();
    }
    host
}

fn trim_git_suffix(value: &str) -> &str {
    value.strip_suffix(".git").unwrap_or(value)
}

pub async fn get_has_changes(cwd: &Path) -> Option<bool> {
    timeout(GIT_COMMAND_TIMEOUT, crate::status::has_changes(cwd.to_path_buf()))
        .await
        .ok()?
        .ok()
}

fn parse_git_remote_urls(stdout: &str) -> Option<BTreeMap<String, String>> {
    let mut remotes = BTreeMap::new();
    for line in stdout.lines() {
        let line = if let Some((prefix, annotation)) = line.rsplit_once(") [")
            && annotation.ends_with(']')
        {
            // Keep the direction's closing parenthesis for ordinary parsing.
            &line[..prefix.len() + 1]
        } else {
            line
        };
        let Some(fetch_line) = line.strip_suffix(" (fetch)") else {
            continue;
        };

        let Some((name, url_part)) = fetch_line
            .split_once('\t')
            .or_else(|| fetch_line.split_once(' '))
        else {
            continue;
        };

        let url = url_part.trim_start();
        if !url.is_empty() {
            remotes.insert(name.to_string(), url.to_string());
        }
    }

    if remotes.is_empty() {
        None
    } else {
        Some(remotes)
    }
}

/// A minimal commit summary entry used for pickers (subject + timestamp + sha).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommitLogEntry {
    pub sha: String,
    /// Unix timestamp (seconds since epoch) of the commit time (committer time).
    pub timestamp: i64,
    /// Single-line subject of the commit message.
    pub subject: String,
}

/// Return at most `limit` (capped at 1,000) commits reachable from HEAD.
/// Each entry contains the SHA, commit timestamp (seconds), and subject line.
/// Returns an empty vector for a zero limit, outside a repository, or on error/timeout.
pub async fn recent_commits(cwd: &Path, limit: usize) -> Vec<CommitLogEntry> {
    if limit == 0 {
        return Vec::new();
    }
    let limit = limit.min(MAX_RECENT_COMMITS).to_string();
    let args = [
        "log",
        "-n",
        &limit,
        "--no-show-signature",
        "--no-notes",
        "--no-decorate",
        "--no-color",
        "--no-patch",
        "--encoding=UTF-8",
        "--pretty=format:%H%x1f%ct%x1f%s",
    ];
    // The log result supplies the repository/error discriminator without a
    // separate membership subprocess.
    let Some(log_out) = run_git_command_with_timeout(&args, cwd).await else {
        return Vec::new();
    };
    if !log_out.status.success() {
        return Vec::new();
    }

    let text = String::from_utf8_lossy(&log_out.stdout);
    let mut entries: Vec<CommitLogEntry> = Vec::new();
    for line in text.lines() {
        let mut parts = line.splitn(3, '\u{001f}');
        let sha = parts.next().unwrap_or("").trim();
        let ts_s = parts.next().unwrap_or("").trim();
        let subject = parts.next().unwrap_or("").trim();
        if sha.is_empty() || ts_s.is_empty() {
            continue;
        }
        let timestamp = ts_s.parse::<i64>().unwrap_or(0);
        entries.push(CommitLogEntry {
            sha: sha.to_string(),
            timestamp,
            subject: subject.to_string(),
        });
    }

    entries
}

async fn get_git_remotes(cwd: &Path) -> Option<Vec<String>> {
    let output = run_git_command_with_timeout(&["remote"], cwd).await?;
    if !output.status.success() {
        return None;
    }
    let mut remotes: Vec<String> = String::from_utf8(output.stdout)
        .ok()?
        .lines()
        .map(str::to_string)
        .collect();
    if let Some(pos) = remotes.iter().position(|r| r == "origin") {
        let origin = remotes.remove(pos);
        remotes.insert(0, origin);
    }
    Some(remotes)
}

/// Attempt to determine the repository's default branch name.
///
/// Preference order:
/// 1) The symbolic ref at `refs/remotes/<remote>/HEAD` for the first remote (origin prioritized)
/// 2) Local fallback to existing `main` or `master` if present
async fn get_default_branch(cwd: &Path, remotes: &[String]) -> Option<String> {
    // Prefer the first remote (with origin prioritized)
    for remote in remotes {
        // Try symbolic-ref, which returns something like: refs/remotes/origin/main
        if let Some(symref_output) = run_git_command_with_timeout(
            &[
                "symbolic-ref",
                "--quiet",
                &format!("refs/remotes/{remote}/HEAD"),
            ],
            cwd,
        )
        .await
            && symref_output.status.success()
            && let Ok(sym) = String::from_utf8(symref_output.stdout)
        {
            let trimmed = sym.trim();
            if let Some(name) = trimmed.strip_prefix(&format!("refs/remotes/{remote}/"))
                && !name.is_empty()
                && name != "HEAD"
            {
                return Some(name.to_string());
            }
        }
    }

    // No remote-derived default; try common local defaults if they exist
    get_default_branch_local(cwd).await
}

/// Determine the repository's default branch name, if available.
///
/// This inspects remote configuration first (including the symbolic `HEAD`
/// reference) and falls back to common local defaults such as `main` or
/// `master`. Returns `None` when the information cannot be determined, for
/// example when the current directory is not inside a Git repository.
pub async fn default_branch_name(cwd: &Path) -> Option<String> {
    timeout(GIT_REMOTE_WORKFLOW_TIMEOUT, async {
        let remotes = get_git_remotes(cwd).await.unwrap_or_default();
        get_default_branch(cwd, &remotes).await
    })
    .await
    .ok()
    .flatten()
}

/// Attempt to determine the repository's default branch name from local branches.
async fn get_default_branch_local(cwd: &Path) -> Option<String> {
    for candidate in ["main", "master"] {
        if let Some(verify) = run_git_command_with_timeout(
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{candidate}"),
            ],
            cwd,
        )
        .await
            && verify.status.success()
        {
            return Some(candidate.to_string());
        }
    }

    None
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

/// Resolve the path that should be used for trust checks. Similar to
/// `[get_git_repo_root]`, but resolves to the root of the main
/// repository. Handles worktrees via filesystem inspection without invoking
/// the `git` executable.
pub async fn resolve_root_git_project_for_trust(
    fs: &dyn ExecutorFileSystem,
    cwd: &AbsolutePathBuf,
) -> Option<AbsolutePathBuf> {
    let repo_root = get_git_repo_root_with_fs(fs, cwd).await?;
    resolve_root_git_project_for_trust_from_checkout(fs, &repo_root).await
}

/// Resolve trust identity for a checkout root already discovered by the caller.
/// This performs the same linked-worktree interpretation without walking cwd again.
pub async fn resolve_root_git_project_for_trust_from_checkout(
    fs: &dyn ExecutorFileSystem,
    repo_root: &AbsolutePathBuf,
) -> Option<AbsolutePathBuf> {
    let dot_git = repo_root.join(".git");
    let dot_git_uri = PathUri::from_abs_path(&dot_git);
    if fs
        .get_metadata(&dot_git_uri, /*sandbox*/ None)
        .await
        .ok()?
        .is_directory
    {
        return Some(repo_root.clone());
    }

    let git_dir_s = fs
        .read_file_text(&dot_git_uri, /*sandbox*/ None)
        .await
        .ok()?;
    let git_dir_rel = git_dir_s.trim().strip_prefix("gitdir:")?.trim();
    if git_dir_rel.is_empty() {
        return None;
    }

    // Resolve pointer text using the selected target's native convention.
    let git_dir_uri = PathUri::from_abs_path(repo_root).join(git_dir_rel).ok()?;
    let worktrees_dir = git_dir_uri.parent()?;
    if worktrees_dir.encoded_path().trim_end_matches('/').rsplit('/').next() != Some("worktrees") {
        return None;
    }

    let common_uri = worktrees_dir.parent()?;
    if common_uri.encoded_path().trim_end_matches('/').rsplit('/').next() != Some(".git") {
        return None;
    }
    for directory in [&git_dir_uri, &common_uri] {
        if !fs.get_metadata(directory, None).await.ok()?.is_directory {
            return None;
        }
    }
    // The path shape alone is not authority. Authenticate both the worktree
    // backlink and its common directory on the selected filesystem.
    let backlink = fs.read_file_text(&git_dir_uri.join("gitdir").ok()?, None).await.ok()?;
    let backlink = git_dir_uri.join(backlink.trim()).ok()?;
    if fs.canonicalize(&backlink, None).await.ok()?
        != fs.canonicalize(&dot_git_uri, None).await.ok()?
    {
        return None;
    }
    // A symlink to another checkout's .git file has the same marker identity,
    // but does not make this directory that worktree. Authenticate its parent
    // separately, while still accepting aliases of the whole checkout.
    let backlink_root = backlink.parent()?;
    let checkout_root = PathUri::from_abs_path(repo_root);
    if fs.canonicalize(&backlink_root, None).await.ok()?
        != fs.canonicalize(&checkout_root, None).await.ok()?
    {
        return None;
    }
    let commondir = fs.read_file_text(&git_dir_uri.join("commondir").ok()?, None).await.ok()?;
    let commondir = git_dir_uri.join(commondir.trim()).ok()?;
    if fs.canonicalize(&commondir, None).await.ok()?
        != fs.canonicalize(&common_uri, None).await.ok()?
    {
        return None;
    }
    common_uri.parent()?.to_abs_path().ok()
}

fn find_ancestor_git_entry(base_dir: &Path) -> Option<PathBuf> {
    let mut dir = base_dir.to_path_buf();

    loop {
        let dot_git = dir.join(".git");
        if dot_git.exists() {
            return Some(dir);
        }

        // Pop one component (go up one directory). `pop` returns false when
        // we have reached the filesystem root.
        if !dir.pop() {
            break;
        }
    }

    None
}

/// Returns the current checked out branch name.
pub async fn current_branch_name(cwd: &Path) -> Option<String> {
    let out = run_git_command_with_timeout(&["branch", "--show-current"], cwd).await?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|name| !name.is_empty())
}

