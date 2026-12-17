use std::collections::BTreeMap;
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use codex_file_system::ExecutorFileSystem;
use codex_file_system::FindUpErrorPolicy;
use codex_file_system::find_nearest_native_ancestor_with_markers;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use futures::StreamExt;
use futures::stream;
use serde::Deserialize;
use serde::Serialize;
use tokio::process::Command;
use tokio::time::Duration as TokioDuration;
use tokio::time::timeout;

use crate::DISABLED_HOOKS_PATH;
use crate::GitSha;
use crate::historical::GIT_ROUTING_ENV;
pub use codex_protocol::protocol::GitInfo;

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
const UNTRACKED_DIFF_CONCURRENCY: usize = 8;
const MAX_DIFF_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// Confirmed, runtime-only repository identity plus stable Git metadata.
/// Mutable worktree, index, and untracked-file observations stay external.
#[derive(Clone, Debug)]
pub struct RepositoryContext {
    pub repo_root: PathBuf,
    pub common_dir: PathBuf,
    pub worktree_git_dir: PathBuf,
    pub git_info: GitInfo,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct GitDiffToRemote {
    pub sha: GitSha,
    pub diff: String,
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

/// Returns the closest git sha to HEAD that is on a remote as well as the diff to that sha.
/// Configured clean filters and submodule worktree-dirtiness checks are disabled;
/// Git's built-in normalization and submodule commit differences still apply.
/// If the complete patch exceeds the capture limit, returns `None` rather than a partial patch.
pub async fn git_diff_to_remote(cwd: &Path) -> Option<GitDiffToRemote> {
    git_diff_to_remote_result(cwd).await.ok()
}

/// Distinguish bounded omission and timeout from an unavailable comparison.
pub async fn git_diff_to_remote_result(cwd: &Path) -> Result<GitDiffToRemote, String> {
    timeout(GIT_REMOTE_WORKFLOW_TIMEOUT, git_diff_to_remote_inner(cwd))
        .await
        .map_err(|_| "Git remote comparison exceeded its operation deadline; no diff returned".to_owned())?
}

async fn git_diff_to_remote_inner(cwd: &Path) -> Result<GitDiffToRemote, String> {
    // Tracked diffs cover the whole repository with root-relative paths, while untracked
    // listings cover only the command directory with paths relative to it. Run from the root.
    let cwd = cwd.to_path_buf();
    let root = tokio::task::spawn_blocking(move || get_git_repo_root(&cwd))
        .await
        .ok()
        .flatten()
        .ok_or("Git repository root unavailable")?;
    let remotes = get_git_remotes(&root).await.ok_or("Git remote inventory unavailable")?;
    let base_sha = find_closest_sha(&root, &remotes)
        .await
        .ok_or("Git remote comparison base unavailable")?;
    let capture_limit_hit = AtomicBool::new(false);
    let mut unsupported = None;
    let diff = diff_against_sha(&root, &base_sha, &capture_limit_hit, &mut unsupported)
        .await
        .ok_or_else(|| {
            if let Some(path) = unsupported {
                return format!("Git remote patch cannot represent untracked embedded repository {path:?}; no partial diff returned");
            }
            (
            if capture_limit_hit.load(Ordering::Relaxed) {
                "Git remote patch exceeded its bounded capture (16 MiB total patch or per-command diagnostics); no partial diff returned"
            } else {
                "Git remote patch unavailable; no diff returned"
            })
            .to_owned()
        })?;

    Ok(GitDiffToRemote { sha: base_sha, diff })
}

/// Run a git command with a timeout to prevent blocking on large repositories
async fn run_git_command_with_timeout(args: &[&str], cwd: &Path) -> Option<std::process::Output> {
    // These callers only inspect repository metadata. Worktree workflows probe
    // once and pass their override directly to the lower-level runner.
    run_git_command_with_timeout_from(
        crate::git_executable_async().await,
        args,
        cwd,
        crate::FsmonitorOverride::Disabled,
    )
    .await
}

struct LocalFsmonitorProbeRunner<'a> {
    git: &'a Path,
    cwd: &'a Path,
}

impl crate::FsmonitorProbeRunner for LocalFsmonitorProbeRunner<'_> {
    async fn run_probe(&mut self, args: &[&str]) -> Option<Vec<u8>> {
        // Both probes are fast, bounded metadata queries that do not inspect the
        // worktree or index, so do not reduce the requested command's timeout.
        // Keep the raw configuration query intact while containing any helper
        // processes started by the selected Git executable or wrapper.
        let args = args.iter().map(OsString::from).collect::<Vec<_>>();
        let output = run_git_command_attempt(
            self.git,
            &args,
            self.cwd,
            crate::FsmonitorOverride::Disabled,
            crate::operations::DEFAULT_GIT_OUTPUT_LIMIT,
        )
        .await?;
        output.status.success().then_some(output.stdout)
    }
}

async fn detect_local_fsmonitor_override(git: &Path, cwd: &Path) -> crate::FsmonitorOverride {
    let mut runner = LocalFsmonitorProbeRunner { git, cwd };
    crate::detect_fsmonitor_override(&mut runner).await
}

async fn run_git_command_with_timeout_from(
    git: &Path,
    args: &[&str],
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
) -> Option<std::process::Output> {
    let args = args.iter().map(OsString::from).collect::<Vec<_>>();
    run_git_command_with_timeout_os_from(git, &args, cwd, fsmonitor).await
}

async fn run_git_command_with_timeout_os_from(
    git: &Path,
    args: &[OsString],
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
) -> Option<std::process::Output> {
    run_git_command_with_options(
        git,
        args,
        cwd,
        fsmonitor,
        crate::operations::DEFAULT_GIT_OUTPUT_LIMIT,
        GitInspectionOptions::default(),
    )
    .await
}

#[derive(Clone, Copy, Default)]
struct GitInspectionOptions<'a> {
    index: Option<&'a Path>,
    object_directory: Option<&'a Path>,
    config: &'a [(OsString, &'static str)],
    safe_directory: Option<&'a Path>,
    stdout_budget: Option<&'a AtomicUsize>,
    capture_limit_hit: Option<&'a AtomicBool>,
}

async fn run_git_command_with_options(
    git: &Path,
    args: &[OsString],
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
    stdout_limit: usize,
    options: GitInspectionOptions<'_>,
) -> Option<std::process::Output> {
    let command_args = git_inspection_args_os(args, fsmonitor, options.safe_directory);
    let mut reservation = GitOutputReservation::new(options.stdout_budget);
    let mut output = run_git_command_attempt_with_options(
        git, &command_args, cwd, fsmonitor, stdout_limit, options, &mut reservation,
    )
    .await?;
    if options.safe_directory.is_none()
        && let Some(retry_args) = safe_directory_retry_args_os(
            args,
            cwd,
            fsmonitor,
            output.status.success(),
            &output.stderr,
        )
    {
        drop(output);
        reservation.release();
        output = run_git_command_attempt_with_options(
            git, &retry_args, cwd, fsmonitor, stdout_limit, options, &mut reservation,
        )
        .await?;
    }
    reservation.commit();
    Some(output)
}

// Hold aggregate stdout capacity while bytes are captured. An abandoned
// attempt returns its reservation; a returned result is counted until the
// operation drops the shared counter.
struct GitOutputReservation<'a> {
    remaining: Option<&'a AtomicUsize>,
    covered: usize,
}

impl<'a> GitOutputReservation<'a> {
    fn new(remaining: Option<&'a AtomicUsize>) -> Self {
        Self {
            remaining,
            covered: 0,
        }
    }

    fn cover_size(&mut self, total: usize) -> std::io::Result<()> {
        let extra = total.saturating_sub(self.covered);
        if extra != 0 {
            if let Some(remaining) = self.remaining {
                remaining
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                        left.checked_sub(extra)
                    })
                    .map_err(|_| git_output_limit_error())?;
            }
            self.covered = total;
        }
        Ok(())
    }

    fn release(&mut self) {
        let covered = std::mem::take(&mut self.covered);
        if let Some(remaining) = self.remaining {
            remaining.fetch_add(covered, Ordering::Relaxed);
        }
    }

    fn commit(&mut self) {
        self.covered = 0;
    }
}

impl Drop for GitOutputReservation<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

fn git_output_limit_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "Git output exceeds the supported capture limit",
    )
}

fn safe_directory_retry_args_os(
    args: &[OsString],
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
    status_success: bool,
    stderr: &[u8],
) -> Option<Vec<OsString>> {
    if !is_passive_git_inspection_os(args) || !is_dubious_ownership_stderr(status_success, stderr) {
        return None;
    }
    let repo_root = get_git_repo_root(cwd)?;
    Some(git_inspection_args_os(
        args,
        fsmonitor,
        Some(repo_root.as_path()),
    ))
}

fn is_passive_git_inspection_os(args: &[OsString]) -> bool {
    // `--literal-pathspecs` only changes how paths match; classify the command after it.
    let args = match args {
        [option, rest @ ..] if option == "--literal-pathspecs" => rest,
        _ => args,
    };
    let Some(command) = args.first().and_then(|arg| arg.to_str()) else {
        return false;
    };
    if command == "remote" {
        return matches!(args, [_])
            || matches!(args, [_, option] if option == "-v")
            || matches!(args, [_, subcommand, _] if subcommand == "get-url");
    }
    matches!(
        command,
        "branch"
            | "diff"
            | "for-each-ref"
            | "log"
            | "ls-files"
            | "merge-base"
            | "rev-list"
            | "rev-parse"
            | "status"
            | "symbolic-ref"
    )
}

fn git_inspection_args_os(
    args: &[OsString],
    fsmonitor: crate::FsmonitorOverride,
    safe_directory: Option<&Path>,
) -> Vec<OsString> {
    let mut command_args = vec![
        OsString::from("-c"),
        OsString::from(format!("core.hooksPath={DISABLED_HOOKS_PATH}")),
        OsString::from("-c"),
        OsString::from(fsmonitor.git_config_arg()),
        OsString::from("-c"),
        OsString::from("core.quotePath=true"),
    ];
    if let Some(safe_directory) = safe_directory {
        command_args.push(OsString::from("-c"));
        let mut safe_directory_arg = OsString::from("safe.directory=");
        safe_directory_arg.push(safe_directory.as_os_str());
        command_args.push(safe_directory_arg);
    }
    command_args.extend(args.iter().cloned());
    command_args
}

pub(crate) fn is_dubious_ownership_stderr(status_success: bool, stderr: &[u8]) -> bool {
    if status_success {
        return false;
    }
    let stderr = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    stderr.contains("detected dubious ownership") && stderr.contains("safe.directory")
}

async fn run_git_command_attempt(
    git: &Path,
    args: &[OsString],
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
    stdout_limit: usize,
) -> Option<std::process::Output> {
    let mut reservation = GitOutputReservation::new(None);
    run_git_command_attempt_with_options(
        git,
        args,
        cwd,
        fsmonitor,
        stdout_limit,
        GitInspectionOptions::default(),
        &mut reservation,
    )
    .await
}

async fn run_git_command_attempt_with_options(
    git: &Path,
    args: &[OsString],
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
    stdout_limit: usize,
    options: GitInspectionOptions<'_>,
    reservation: &mut GitOutputReservation<'_>,
) -> Option<std::process::Output> {
    let mut command = Command::new(git);
    for &name in GIT_ROUTING_ENV {
        command.env_remove(name);
    }
    if let Some(index) = options.index {
        command.env("GIT_INDEX_FILE", index);
    }
    if let Some(objects) = options.object_directory {
        command.env("GIT_OBJECT_DIRECTORY", objects);
    }
    if !options.config.is_empty() {
        // Unlike -c key=value, the numbered environment keys preserve a
        // driver name containing '='.
        for (slot, (key, value)) in options.config.iter().enumerate() {
            command.env(format!("GIT_CONFIG_KEY_{slot}"), key);
            command.env(format!("GIT_CONFIG_VALUE_{slot}"), value);
        }
        command.env("GIT_CONFIG_COUNT", options.config.len().to_string());
    }
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(args)
        .current_dir(cwd)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let result = timeout(
        GIT_COMMAND_TIMEOUT,
        run_git_child(command, fsmonitor, stdout_limit, reservation),
    )
    .await;

    match result {
        Ok(Ok(output)) => Some(output),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::InvalidData => {
            if let Some(limit_hit) = options.capture_limit_hit {
                limit_hit.store(true, Ordering::Relaxed);
            }
            None
        }
        _ => None, // Timeout or error
    }
}

#[cfg(windows)]
struct GitInspectionRoot {
    owned: Option<(codex_utils_pty::ManagedRootProcess, tokio::process::Child)>,
    attached: bool,
    runtime: tokio::runtime::Handle,
}

#[cfg(windows)]
impl Drop for GitInspectionRoot {
    fn drop(&mut self) {
        let Some((managed, child)) = self.owned.take() else {
            return;
        };
        // A cancelled observer may drop the guard outside the launch runtime.
        // Both helpers transfer child and admission before returning the wait
        // future. Dropping that future never aborts retained cleanup.
        let _runtime = self.runtime.enter();
        if self.attached {
            drop(managed.terminate_and_reap(child));
        } else {
            drop(managed.cleanup_after_failed_attach(child));
        }
    }
}

/// Runs the prepared Git child inside a Windows Job so descendants such as
/// clean filters and remote helpers end with the command on timeout or
/// cancellation.
#[cfg(windows)]
async fn run_git_child(
    mut command: Command,
    fsmonitor: crate::FsmonitorOverride,
    stdout_limit: usize,
    reservation: &mut GitOutputReservation<'_>,
) -> std::io::Result<std::process::Output> {
    command.creation_flags(codex_utils_pty::WINDOWS_CREATE_SUSPENDED);
    let managed = codex_utils_pty::ManagedRootProcess::reserve_with_reclaim().await?;
    let runtime = tokio::runtime::Handle::current();
    let (caller_closed, setup_interest) = tokio::sync::oneshot::channel::<()>();
    // Keep the entire native setup under one blocking owner. A timed-out
    // caller cannot abandon an already-started root without retained cleanup.
    let (mut root, stdout, stderr) = tokio::task::spawn_blocking(move || {
        managed.require_descendant_containment()?;
        // Windows child-pipe reads use Tokio's non-cancellable blocking pool.
        // Anonymous temporary files have no pipe writers to await on shutdown.
        let stdout = tempfile::tempfile()?;
        let stderr = tempfile::tempfile()?;
        command
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?);
        let check_interest = || {
            if caller_closed.is_closed() {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "Git process setup was cancelled",
                ))
            } else {
                Ok(())
            }
        };
        check_interest()?;
        let child = command.spawn()?;
        let pid = child.id();
        let mut root = GitInspectionRoot {
            owned: Some((managed, child)),
            attached: false,
            runtime,
        };
        check_interest()?;
        let pid = pid.ok_or_else(|| std::io::Error::other("missing Git process id"))?;
        let (managed, _) = root.owned.as_ref().ok_or_else(|| std::io::Error::other("Git root no longer owned"))?;
        managed.attach_and_resume(pid)?;
        root.attached = true;
        Ok::<_, std::io::Error>((root, stdout, stderr))
    })
    .await
    .map_err(std::io::Error::other)??;
    drop(setup_interest);

    let (managed, child) = root.owned.as_mut().ok_or_else(|| std::io::Error::other("Git root no longer owned"))?;
    let status = loop {
        tokio::select! {
            status = child.wait() => break status?,
            _ = tokio::time::sleep(TokioDuration::from_millis(10)) => {
                crate::operations::check_git_output_limits(&stdout, &stderr, stdout_limit)?;
                if reservation.remaining.is_some() {
                    reservation.cover_size(stdout.metadata()?.len() as usize)?;
                }
            }
        }
    };
    let stdout_limit = if reservation.remaining.is_some() {
        crate::operations::check_git_output_limits(&stdout, &stderr, stdout_limit)?;
        let captured = stdout.metadata()?.len();
        if captured > stdout_limit as u64 {
            return Err(git_output_limit_error());
        }
        reservation.cover_size(captured as usize)?;
        reservation.covered
    } else {
        stdout_limit
    };
    let output = tokio::task::spawn_blocking(move || {
        crate::operations::read_git_output(stdout, stderr, status, stdout_limit)
    })
    .await
    .map_err(std::io::Error::other)??;
    if fsmonitor == crate::FsmonitorOverride::BuiltIn
        && output
            .status
            .code()
            .is_some_and(|code| code == 0 || code == 1)
    {
        // A completed inspection may intentionally have started Git's
        // built-in fsmonitor daemon. Timeout and cancellation never reach
        // this transfer of ownership.
        managed.preserve_descendants()?;
    }
    // A successful collection already reaped the root. Ordinary Job close
    // still ends descendants unless the completed inspection preserved them.
    drop(root.owned.take());
    Ok(output)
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

/// Enumerate configured remote-tracking candidates once, binding later
/// merge-base work to the exact tips rather than to mutable names.
async fn remote_ref_tips(cwd: &Path) -> Option<BTreeMap<String, String>> {
    let output = run_git_command_with_timeout(
        &[
            "for-each-ref",
            "--sort=refname",
            "--format=%(refname)%09%(objectname)%09%(symref)",
            "refs/remotes",
        ],
        cwd,
    )
    .await?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let mut tips = BTreeMap::new();
    for line in text.lines() {
        let (reference, tip) = line.split_once('\t')?;
        let (oid, symref) = tip.split_once('\t')?;
        if !crate::historical::valid_oid(oid) {
            return None;
        }
        if symref.is_empty() {
            tips.insert(reference.to_owned(), oid.to_owned());
        }
    }
    Some(tips)
}

// Keep current branch, default, then additional branches; remotes stay
// origin-first within a branch. Strictly smaller distance wins, preserving
// deterministic preference for equal-distance merge bases.
async fn find_closest_sha(cwd: &Path, remotes: &[String]) -> Option<GitSha> {
    if remotes.is_empty() {
        return None;
    }
    let output = run_git_command_with_timeout(
        &["rev-parse", "HEAD", "--abbrev-ref", "HEAD"],
        cwd,
    )
    .await?;
    output.status.success().then_some(())?;
    let head_info = String::from_utf8(output.stdout).ok()?;
    let mut head_fields = head_info.lines();
    let head = head_fields.next()?;
    let current_branch = head_fields.next()?.trim();
    if !crate::historical::valid_oid(head) || head_fields.next().is_some() {
        return None;
    }

    let prefixes = remotes
        .iter()
        .map(|remote| format!("refs/remotes/{remote}/"))
        .collect::<Vec<_>>();
    let (default_branch, tips) = tokio::join!(
        get_default_branch(cwd, remotes),
        remote_ref_tips(cwd),
    );
    let tips = tips?;
    let mut branches = Vec::new();
    let mut seen = HashSet::new();
    let mut add_branch = |branch: &str| {
        if !branch.is_empty() && branch != "HEAD" && seen.insert(branch.to_string()) {
            branches.push(branch.to_string());
        }
    };
    add_branch(current_branch);
    if let Some(default_branch) = default_branch.as_deref() {
        add_branch(default_branch);
    }
    for prefix in &prefixes {
        for (reference, _) in tips.range(prefix.clone()..) {
            let Some(branch) = reference.strip_prefix(prefix.as_str()) else {
                break;
            };
            add_branch(branch);
        }
    }

    let mut closest = None::<(String, usize)>;
    let mut distances = BTreeMap::<String, usize>::new();
    let mut candidates = BTreeMap::<&str, Vec<&str>>::new();
    // Build candidates in remote preference order without enumerating absent
    // branch/remote pairs. Branch priority is applied during evaluation.
    for prefix in &prefixes {
        for (reference, tip) in tips.range(prefix.clone()..) {
            let Some(branch) = reference.strip_prefix(prefix) else {
                break;
            };
            if !branch.is_empty() && branch != "HEAD" {
                candidates.entry(branch).or_default().push(tip);
            }
        }
    }
    let mut evaluated_tips = HashSet::new();
    for branch in branches {
        for tip in candidates.remove(branch.as_str()).unwrap_or_default() {
            if !evaluated_tips.insert(tip) {
                continue;
            }
            let output = run_git_command_with_timeout(&["merge-base", head, tip], cwd).await?;
            if output.status.code() == Some(1) {
                // This actual candidate has unrelated history.
                continue;
            }
            if !output.status.success() {
                return None;
            }
            let text = String::from_utf8(output.stdout).ok()?;
            let base = text.trim();
            if !crate::historical::valid_oid(base) {
                return None;
            }
            if base == head {
                return Some(GitSha::new(head));
            }
            let distance = if let Some(distance) = distances.get(base) {
                *distance
            } else {
                let range = format!("{base}..{head}");
                let Some(output) =
                    run_git_command_with_timeout(&["rev-list", "--count", &range], cwd).await
                else {
                    continue;
                };
                if !output.status.success() {
                    continue;
                }
                let text = String::from_utf8(output.stdout).ok()?;
                let distance = text.trim().parse::<usize>().ok()?;
                distances.insert(base.to_owned(), distance);
                distance
            };
            if closest.as_ref().is_none_or(|(_, best)| distance < *best) {
                closest = Some((base.to_owned(), distance));
            }
        }
    }
    closest.map(|(sha, _)| GitSha::new(&sha))
}

async fn remote_diff_filter_config(git: &Path, cwd: &Path) -> Option<Vec<(OsString, &'static str)>> {
    let args = [
        "config",
        "--null",
        "--includes",
        "--get-regexp",
        r"^filter\..*\.(clean|process|required)$",
    ]
    .map(OsString::from);
    // A raw config query can otherwise silently omit a dubious repository's
    // local configuration. Match the exact checkout that passive inspection
    // is already allowed to read; never use a global safe.directory wildcard.
    let safe_directory = std::path::absolute(cwd).ok()?;
    let output = run_git_command_with_options(
        git,
        &args,
        cwd,
        crate::FsmonitorOverride::Disabled,
        1024 * 1024,
        GitInspectionOptions {
            safe_directory: Some(&safe_directory),
            ..GitInspectionOptions::default()
        },
    )
    .await?;
    if output.status.code() == Some(1) && output.stdout.is_empty() && output.stderr.is_empty() {
        return Some(Vec::new());
    }
    if !output.status.success() {
        return None;
    }
    let config = output.stdout.strip_suffix(b"\0")?;
    let mut overrides = BTreeMap::new();
    for entry in config.split(|byte| *byte == 0) {
        let key = entry.split(|byte| *byte == b'\n').next()?;
        let value = if key.ends_with(b".required") {
            "false"
        } else if key.ends_with(b".clean") || key.ends_with(b".process") {
            ""
        } else {
            return None;
        };
        overrides.insert(os_string_from_git_bytes(key)?, value);
    }
    Some(overrides.into_iter().collect())
}

async fn remote_diff_private_index(
    git: &Path,
    cwd: &Path,
) -> Option<(tempfile::TempDir, PathBuf)> {
    let output = run_git_command_with_options(
        git,
        &["rev-parse", "--git-path", "index"].map(OsString::from),
        cwd,
        crate::FsmonitorOverride::Disabled,
        32 * 1024,
        GitInspectionOptions::default(),
    )
    .await?;
    output.status.success().then_some(())?;
    let live = cwd.join(parse_git_path_record(&output.stdout)?);
    tokio::task::spawn_blocking(move || {
        let directory = tempfile::tempdir().ok()?;
        #[cfg(windows)]
        let _ = std::fs::create_dir(directory.path().join("untracked-empty"));
        let copy = directory.path().join("index");
        match std::fs::File::open(live) {
            Ok(mut source) => {
                let modified = source.metadata().ok()?.modified().ok()?;
                let mut target = std::fs::File::create(&copy).ok()?;
                std::io::copy(&mut source, &mut target).ok()?;
                // Git uses the index mtime to identify racily-clean entries.
                target
                    .set_times(std::fs::FileTimes::new().set_modified(modified))
                    .ok()?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        Some((directory, copy))
    })
    .await
    .ok()?
}

async fn diff_against_sha(
    cwd: &Path,
    sha: &GitSha,
    capture_limit_hit: &AtomicBool,
    unsupported: &mut Option<OsString>,
) -> Option<String> {
    let git = crate::git_executable_async().await;
    let (fsmonitor, filters, private_index) = tokio::join!(
        detect_local_fsmonitor_override(git, cwd),
        remote_diff_filter_config(git, cwd),
        remote_diff_private_index(git, cwd),
    );
    let mut filters = filters?;
    // Never publish shared-index objects from a private rewrite; EOL
    // warnings alone are not part of the returned patch.
    filters.push((OsString::from("core.splitIndex"), "false"));
    filters.push((OsString::from("core.safecrlf"), "false"));
    let (_private_directory, private_index) = private_index?;
    let remaining = AtomicUsize::new(MAX_DIFF_OUTPUT_BYTES);
    let patch_options = GitInspectionOptions {
        index: Some(&private_index),
        config: &filters,
        stdout_budget: Some(&remaining),
        capture_limit_hit: Some(capture_limit_hit),
        ..GitInspectionOptions::default()
    };
    let tracked_args = [
        "diff",
        "--no-textconv",
        "--no-ext-diff",
        "--no-color",
        "--binary",
        "--full-index",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        // Do not run a submodule's own worktree inspection and filters.
        "--ignore-submodules=dirty",
        &sha.0,
        "--",
    ]
    .map(OsString::from);
    let untracked_args = ["ls-files", "-z", "--others", "--exclude-standard"].map(OsString::from);
    let (tracked, untracked) = tokio::join!(
        run_git_command_with_options(
            git,
            &tracked_args,
            cwd,
            fsmonitor,
            MAX_DIFF_OUTPUT_BYTES,
            patch_options,
        ),
        run_git_command_with_options(
            git,
            &untracked_args,
            cwd,
            fsmonitor,
            MAX_DIFF_OUTPUT_BYTES,
            GitInspectionOptions {
                index: patch_options.index,
                ..GitInspectionOptions::default()
            },
        ),
    );
    let tracked = tracked?;
    if !capture_diff_succeeded(&tracked) {
        return None;
    }
    let mut diff = String::from_utf8(tracked.stdout).ok()?;

    let untracked = untracked?;
    if !untracked.status.success() {
        return None;
    }
    let untracked = parse_nul_terminated_paths(untracked.stdout)?;
    if let Some(path) = untracked.iter().find(|path| path.as_encoded_bytes().ends_with(b"/")) {
        *unsupported = Some(path.clone());
        return None;
    }
    #[cfg(windows)]
    append_windows_untracked_patches(
        git,
        cwd,
        fsmonitor,
        patch_options,
        &untracked,
        _private_directory.path(),
        &mut diff,
    )
    .await?;
    #[cfg(not(windows))]
    append_untracked_patches(git, cwd, fsmonitor, patch_options, &untracked, &mut diff).await?;
    Some(diff)
}

fn no_index_patch_args() -> [OsString; 9] {
    [
        "diff",
        "--no-textconv",
        "--no-ext-diff",
        "--no-color",
        "--binary",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--no-index",
        "--",
    ]
    .map(OsString::from)
}

async fn append_untracked_patches(
    git: &Path,
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
    patch_options: GitInspectionOptions<'_>,
    untracked: &[OsString],
    diff: &mut String,
) -> Option<()> {
    let futures = (0..untracked.len()).map(|index| async move {
        let file = &untracked[index];
        let args = no_index_patch_args()
            .into_iter()
            .chain([
                OsString::from(DISABLED_HOOKS_PATH),
                if file == "-" { OsString::from("./-") } else { file.clone() },
            ])
            .collect::<Vec<_>>();
        let output = run_git_command_with_options(
            git,
            &args,
            cwd,
            fsmonitor,
            MAX_DIFF_OUTPUT_BYTES,
            patch_options,
        )
        .await?;
        capture_diff_succeeded(&output).then_some((index, output.stdout))
    });
    // Admit later paths as soon as any child settles, but keep the original
    // ls-files order in the assembled patch.
    let mut captures = stream::iter(futures).buffer_unordered(UNTRACKED_DIFF_CONCURRENCY);
    let mut parts = Vec::new();
    while let Some(capture) = captures.next().await {
        parts.push(capture?);
    }
    parts.sort_unstable_by_key(|(index, _)| *index);
    let captured_bytes =
        MAX_DIFF_OUTPUT_BYTES - patch_options.stdout_budget?.load(Ordering::Relaxed);
    diff.reserve_exact(captured_bytes.checked_sub(diff.len())?);
    for (_, bytes) in parts {
        diff.push_str(str::from_utf8(&bytes).ok()?);
    }
    Some(())
}

#[cfg(windows)]
fn windows_untracked_batch_root(file: &std::ffi::OsStr) -> Option<&str> {
    let file = file.to_str()?;
    // This fast path validates the exact, unquoted patch headers without
    // decoding Git's pathname quoting. Other names keep the single-path path.
    if !file.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b)) {
        return None;
    }
    let (root, _) = file.split_once('/')?;
    // Using "." for root-level files would change the paths Git looks up in
    // attributes (including anchored rules), even if we fixed the headers.
    (!matches!(root, "" | "-" | "." | "..")).then_some(root)
}

#[cfg(windows)]
async fn append_windows_untracked_patches(
    git: &Path,
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
    patch_options: GitInspectionOptions<'_>,
    untracked: &[OsString],
    scratch: &Path,
    diff: &mut String,
) -> Option<()> {
    // Bound both native setup and Windows command-line use. Twice the encoded
    // path length covers UTF-16 and escaping for literal-path arguments.
    const MAX_ARGUMENT_UNITS: usize = 8192;
    const MAX_PATHS_PER_BATCH: usize = 256;
    let empty_directory = scratch.join("untracked-empty");
    let mut object_directory = None;
    let mut directory_batch_supported = true;
    let mut cursor = 0;
    while cursor < untracked.len() {
        let start = cursor;
        let mut units = 0;
        while let Some(file) = untracked.get(cursor) {
            let next = units + file.as_encoded_bytes().len().saturating_mul(2) + 4;
            if cursor - start == MAX_PATHS_PER_BATCH || next > MAX_ARGUMENT_UNITS {
                break;
            }
            units = next;
            cursor += 1;
        }
        // Oversized individual paths still reach the original path.
        if cursor == start {
            cursor += 1;
        }
        let paths = &untracked[start..cursor];
        if paths.len() >= 2 {
            if directory_batch_supported
                && let Some(root) = windows_untracked_batch_root(&paths[0])
                && paths.iter().all(|path| windows_untracked_batch_root(path) == Some(root))
            {
                if capture_windows_untracked_batch(
                    git, cwd, fsmonitor, patch_options, paths, root, &empty_directory, diff,
                )
                .await
                .is_some()
                {
                    continue;
                }
                // Older Git versions may reject directory-diff pathspecs.
                directory_batch_supported = false;
            }
            if object_directory.is_none() {
                object_directory = Some(windows_untracked_objects(git, cwd, fsmonitor, scratch).await);
            }
            if let Some(objects) = object_directory.as_ref().and_then(Option::as_deref)
                && capture_windows_untracked_index(
                    git, cwd, fsmonitor, patch_options, paths, objects, diff,
                )
                .await
                .is_some()
            {
                continue;
            }
        }
        append_untracked_patches(git, cwd, fsmonitor, patch_options, paths, diff).await?;
    }
    Some(())
}

#[cfg(windows)]
async fn windows_untracked_objects(
    git: &Path,
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
    scratch: &Path,
) -> Option<PathBuf> {
    let output = run_git_command_with_options(
        git,
        &["rev-parse", "--path-format=absolute", "--git-path", "objects"].map(OsString::from),
        cwd,
        fsmonitor,
        32 * 1024,
        GitInspectionOptions::default(),
    )
    .await?;
    if !output.status.success() {
        return None;
    }
    let alternate = parse_git_path_record(&output.stdout)?;
    if !alternate.is_absolute() {
        return None;
    }
    let records = format!("{}\n", alternate.to_str()?);
    let directory = scratch.join("untracked-objects");
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir(&directory).ok()?;
        std::fs::create_dir(directory.join("info")).ok()?;
        // Keep existing objects visible for the same abbreviated patch IDs,
        // but never write intent-to-add's empty blob to the live object store.
        std::fs::write(directory.join("info").join("alternates"), records).ok()?;
        Some(directory)
    })
    .await
    .ok()?
}

#[cfg(windows)]
async fn capture_windows_untracked_index(
    git: &Path,
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
    patch_options: GitInspectionOptions<'_>,
    paths: &[OsString],
    objects: &Path,
    diff: &mut String,
) -> Option<()> {
    use std::os::windows::fs::MetadataExt;

    // Intent-to-add preserves exact repository-relative attribute lookup.
    // Special files use no-index directly: an index entry can interpret
    // symlinks, submodules, or reparse points differently than no-index.
    let worktree = cwd.to_path_buf();
    let candidates = paths.to_vec();
    let parent = objects.parent()?.to_path_buf();
    let index = tokio::task::spawn_blocking(move || {
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        for path in candidates {
            // The established single-file path spells "-" as "./-".
            if path == "-" {
                return None;
            }
            let meta = std::fs::symlink_metadata(worktree.join(path)).ok()?;
            if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return None;
            }
        }
        tempfile::tempdir_in(parent).ok()
    })
    .await
    .ok()??;
    let index_file = index.path().join("index");
    let settings = GitInspectionOptions {
        index: Some(&index_file),
        object_directory: Some(objects),
        stdout_budget: None,
        capture_limit_hit: None,
        ..patch_options
    };
    let mut add_args = ["--literal-pathspecs", "add", "--intent-to-add", "--sparse", "--"]
        .map(OsString::from)
        .to_vec();
    add_args.extend_from_slice(paths);
    let added = run_git_command_with_options(git, &add_args, cwd, fsmonitor, 32 * 1024, settings)
        .await?;
    if !added.status.success() || !added.stderr.is_empty() || !added.stdout.is_empty() {
        return None;
    }
    let diff_args = [
        "diff",
        "--ita-invisible-in-index",
        "--no-textconv",
        "--no-ext-diff",
        "--no-renames",
        "--no-color",
        "--binary",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--ignore-submodules=all",
        "--",
    ]
    .map(OsString::from);
    let remaining = patch_options.stdout_budget?;
    let output = run_git_command_with_options(
        git, &diff_args, cwd, fsmonitor, remaining.load(Ordering::Relaxed), settings,
    )
    .await?;
    if !output.status.success() || !output.stderr.is_empty() {
        return None;
    }
    append_validated_untracked_batch(paths, remaining, &output.stdout, diff)
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
async fn capture_windows_untracked_batch(
    git: &Path,
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
    patch_options: GitInspectionOptions<'_>,
    paths: &[OsString],
    root: &str,
    empty_directory: &Path,
    diff: &mut String,
) -> Option<()> {
    // Comparing two directories makes Git accept literal pathspecs. Use the
    // actual root-relative directory name so Git reads the same paths, with
    // the same attribute lookup and patch labels as single-path no-index.
    let mut args = vec![OsString::from("--literal-pathspecs")];
    args.extend(no_index_patch_args());
    args.push(empty_directory.as_os_str().to_os_string());
    args.push(OsString::from(root));
    for path in paths {
        let arg = path.to_str()?.strip_prefix(root)?.strip_prefix('/')?;
        args.push(OsString::from(arg));
    }
    let remaining = patch_options.stdout_budget?;
    let output = run_git_command_with_options(
        git,
        &args,
        cwd,
        fsmonitor,
        remaining.load(Ordering::Relaxed),
        GitInspectionOptions {
            // Only debit the shared patch budget after validating this
            // speculative capture. No other patch captures run concurrently.
            stdout_budget: None,
            capture_limit_hit: None,
            ..patch_options
        },
    )
    .await?;
    if !capture_diff_succeeded(&output) {
        return None;
    }
    append_validated_untracked_batch(paths, remaining, &output.stdout, diff)
}

#[cfg(windows)]
fn append_validated_untracked_batch(
    paths: &[OsString],
    remaining: &AtomicUsize,
    stdout: &[u8],
    diff: &mut String,
) -> Option<()> {
    let patch = str::from_utf8(stdout).ok()?;
    let mut parts = BTreeMap::new();
    let ends = patch
        .match_indices("\ndiff --git ")
        .map(|(i, _)| i + 1)
        .chain([patch.len()]);
    let mut start = 0;
    for end in ends {
        let block = patch.get(start..end)?;
        start = end;
        let (header, body) = block.split_once('\n')?;
        let (a, b) = crate::apply::parse_diff_git_paths(header.strip_prefix("diff --git ")?)?;
        let a = a.strip_prefix(b"a/")?;
        let b = b.strip_prefix(b"b/")?;
        // Only accept a complete inventory of unchanged pathname identities
        // and ordinary additions. Never take a partial or special-file patch.
        if a != b
            || !matches!(body.lines().next()?, "new file mode 100644" | "new file mode 100755")
            || parts.insert(std::str::from_utf8(a).ok()?.to_owned(), block).is_some()
        {
            return None;
        }
    }
    if parts.len() != paths.len() {
        return None;
    }
    // diff.orderFile and directory traversal can reorder native output.
    let ordered = paths
        .iter()
        .map(|path| parts.remove(path.to_str()?))
        .collect::<Option<Vec<_>>>()?;
    remaining
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
            left.checked_sub(patch.len())
        })
        .ok()?;
    diff.reserve_exact(patch.len());
    for block in ordered {
        diff.push_str(block);
    }
    Some(())
}

fn capture_diff_succeeded(output: &std::process::Output) -> bool {
    output.status.success()
        || (output.status.code() == Some(1) && output.stderr.is_empty())
}

fn parse_nul_terminated_paths(output: Vec<u8>) -> Option<Vec<OsString>> {
    if !output.is_empty() && output.last() != Some(&0) {
        return None;
    }
    output
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(os_string_from_git_bytes)
        .collect()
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

