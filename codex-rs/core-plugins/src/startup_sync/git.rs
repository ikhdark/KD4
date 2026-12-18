use super::CURATED_TREE_REVISION;
use super::Deadline;
use super::Refresh;
use super::SyncError;
use super::activate_curated_repo;
use super::committed_revision;
use super::curated_plugins_repo_path;
use super::curated_plugins_sha_path;
use super::ensure_marketplace_manifest_exists;
use super::lock_publication_until;
use super::lock_snapshot_until;
use super::marketplace_manifest_present;
use super::publish_curated_plugins_sha;
use super::stage_curated_plugins_sha;
use crate::bounded_command::CommandError;
use crate::bounded_command::REPOSITORY_LOCAL_GIT_ENVIRONMENT_VARIABLES;
use crate::bounded_command::ensure_git_success;
use crate::bounded_command::run_command;
use std::path::Path;
use std::process::Command;
use std::process::Output;
use std::time::Duration;

const OPENAI_PLUGINS_GIT_URL: &str = "https://github.com/openai/plugins.git";
const CURATED_PLUGINS_FETCH_REF: &str = "refs/codex/curated-sync";

const CURATED_PLUGINS_GIT_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) fn sync_openai_plugins_repo_via_git(
    refresh: &Refresh<'_>,
    git_binary: &Path,
) -> Result<String, SyncError> {
    let repo_path = curated_plugins_repo_path(refresh.home);
    let sha_path = curated_plugins_sha_path(refresh.home);
    let remote_sha = git_ls_remote_head_sha(git_binary, refresh.deadline)?;
    let local_git_head = {
        let _publication = lock_publication_until(refresh.home, false, refresh.deadline)?;
        let current_sha = committed_revision(refresh.home)?;
        if !repo_path.join(".git").is_dir() {
            if current_sha.as_deref() == Some(remote_sha.as_str()) {
                // A committed ZIP at this revision needs no Git metadata migration.
                return Ok(remote_sha);
            }
            None
        } else {
            match git_head_sha(&repo_path, git_binary, refresh.deadline) {
                Ok(head) if head == remote_sha && marketplace_manifest_present(&repo_path)? => {
                    if current_sha.as_deref() == Some(remote_sha.as_str()) {
                        return Ok(remote_sha);
                    }
                    if !repo_path.join(CURATED_TREE_REVISION).exists() {
                        drop(_publication);
                        return repair_curated_git_revision(refresh, &sha_path, remote_sha);
                    }
                    Some(head)
                }
                Ok(head) => Some(head),
                Err(SyncError::Transport(_)) => None,
                Err(err) => return Err(err),
            }
        }
    };

    let staged_repo_dir = refresh.prepare_staging(&repo_path)?;
    run_staging_git(
        staged_repo_dir.path(),
        git_binary,
        &["init"],
        "git init curated plugins repo",
        refresh.deadline,
    )?;

    if local_git_head.is_some() {
        let _publication = lock_publication_until(refresh.home, false, refresh.deadline)?;
        if let Some(sha) = refresh.superseding_revision()? {
            return Ok(sha);
        }
        // Reuse the prior commit for negotiation without modifying the live checkout.
        fetch_curated_plugins_commit_from(
            staged_repo_dir.path(),
            &repo_path,
            "HEAD",
            git_binary,
            "git seed curated plugins staging checkout",
            refresh.deadline,
        )?;
    }
    fetch_curated_plugins_commit_from(
        staged_repo_dir.path(),
        OPENAI_PLUGINS_GIT_URL.as_ref(),
        &remote_sha,
        git_binary,
        "git fetch curated plugins repo",
        refresh.deadline,
    )?;

    run_staging_git(
        staged_repo_dir.path(),
        git_binary,
        &["reset", "--hard", CURATED_PLUGINS_FETCH_REF],
        "git reset curated plugins repo",
        refresh.deadline,
    )?;
    run_staging_git(
        staged_repo_dir.path(),
        git_binary,
        &["clean", "-fdx"],
        "git clean curated plugins repo",
        refresh.deadline,
    )?;
    let fetched_sha = git_head_sha(staged_repo_dir.path(), git_binary, refresh.deadline)?;
    if fetched_sha != remote_sha {
        return Err(SyncError::Transport(format!(
            "curated plugins fetch HEAD mismatch: expected {remote_sha}, got {fetched_sha}"
        )));
    }

    ensure_marketplace_manifest_exists(staged_repo_dir.path())?;
    activate_curated_repo(refresh, staged_repo_dir, &remote_sha)
}

fn repair_curated_git_revision(
    refresh: &Refresh<'_>,
    sha_path: &Path,
    revision: String,
) -> Result<String, SyncError> {
    refresh.deadline.remaining("preparing the curated plugins revision repair")?;
    let staged_sha = stage_curated_plugins_sha(sha_path, &revision).map_err(SyncError::Local)?;
    let _snapshot = lock_snapshot_until(refresh.home, refresh.deadline)?;
    let _publication = lock_publication_until(refresh.home, true, refresh.deadline)?;
    if let Some(sha) = refresh.superseding_revision()? {
        return Ok(sha);
    }
    refresh.deadline.remaining("committing the curated plugins revision repair")?;
    publish_curated_plugins_sha(staged_sha, sha_path).map_err(SyncError::Local)?;
    Ok(revision)
}

fn fetch_curated_plugins_commit_from(
    repo_path: &Path,
    source: &Path,
    source_revision: &str,
    git_binary: &Path,
    context: &str,
    deadline: Deadline,
) -> Result<(), SyncError> {
    let fetch_refspec = format!("+{source_revision}:{CURATED_PLUGINS_FETCH_REF}");
    let mut command = git_command(git_binary);
    command
        .arg("-C")
        .arg(repo_path)
        .args(["fetch", "--depth", "1", "--no-tags"])
        .arg(source)
        .arg(fetch_refspec);
    run_curated_git(&mut command, context, deadline, false).map(|_| ())
}

fn run_staging_git(
    repo_path: &Path,
    git_binary: &Path,
    args: &[&str],
    context: &str,
    deadline: Deadline,
) -> Result<(), SyncError> {
    let mut command = git_command(git_binary);
    command.arg("-C").arg(repo_path).args(args);
    run_curated_git(&mut command, context, deadline, true).map(|_| ())
}

fn run_curated_git(
    command: &mut Command,
    context: &str,
    deadline: Deadline,
    local_checkout: bool,
) -> Result<Output, SyncError> {
    deadline.remaining(context)?;
    // Git only exposes a status and diagnostic for a failed fetch, which both
    // uses the network and writes local objects. Recognize explicit local failures.
    command.env("LC_ALL", "C");
    let output = run_command(command, context, CURATED_PLUGINS_GIT_TIMEOUT, Some(deadline.0))
        .map_err(|err| match err {
            CommandError::Local(detail) => SyncError::Local(detail),
            CommandError::Transport(detail) => SyncError::Transport(detail),
            CommandError::Deadline => SyncError::deadline(context),
        })?;
    deadline.remaining(context)?;
    ensure_git_success(&output, context).map_err(|err| {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let storage_failure = stderr.lines().any(|line| {
            (line.starts_with("error: ") || line.starts_with("fatal: "))
                && (line.contains("No space left on device")
                    || line.contains("Disk quota exceeded")
                    || line.contains("Read-only file system")
                    || (line.contains("Permission denied")
                        && (line.contains("index file")
                            || line.contains("'.git/")
                            || line.contains("object database")
                            || line.contains("lock file"))))
        });
        if local_checkout || storage_failure {
            SyncError::Local(err)
        } else {
            SyncError::Transport(err)
        }
    })?;
    Ok(output)
}

fn git_ls_remote_head_sha(git_binary: &Path, deadline: Deadline) -> Result<String, SyncError> {
    let mut command = git_command(git_binary);
    command.arg("ls-remote").arg(OPENAI_PLUGINS_GIT_URL).arg("HEAD");
    let output = run_curated_git(&mut command, "git ls-remote curated plugins repo", deadline, false)?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let Some(first_line) = stdout.lines().next() else {
        return Err(SyncError::Transport(
            "git ls-remote returned empty output for curated plugins repo".to_string(),
        ));
    };
    let Some((sha, _)) = first_line.split_once('\t') else {
        return Err(SyncError::Transport(format!(
            "unexpected git ls-remote output for curated plugins repo: {first_line}"
        )));
    };
    if sha.is_empty() {
        return Err(SyncError::Transport(
            "git ls-remote returned empty sha for curated plugins repo".to_string(),
        ));
    }
    Ok(sha.to_string())
}

fn git_head_sha(repo_path: &Path, git_binary: &Path, deadline: Deadline) -> Result<String, SyncError> {
    let output = run_curated_git(
        git_command(git_binary)
            .arg("-C")
            .arg(repo_path)
            .arg("rev-parse")
            .arg("HEAD"),
        &format!("git rev-parse HEAD in {}", repo_path.display()),
        deadline,
        false,
    )?;

    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sha.is_empty() {
        return Err(SyncError::Transport(format!(
            "git rev-parse HEAD returned empty output in {}",
            repo_path.display()
        )));
    }
    Ok(sha)
}

fn git_command(git_binary: &Path) -> Command {
    let mut command = Command::new(git_binary);
    command.env("GIT_OPTIONAL_LOCKS", "0");
    for name in REPOSITORY_LOCAL_GIT_ENVIRONMENT_VARIABLES {
        command.env_remove(name);
    }
    command
}
