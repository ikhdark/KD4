use super::Deadline;
use super::Refresh;
use super::SyncError;
use super::activate_curated_repo;
use super::committed_revision;
use super::curated_plugins_repo_path;
use super::ensure_marketplace_manifest_exists;
use super::lock_publication_until;
use crate::bounded_command::CommandError;
use crate::bounded_command::GIT_COMMAND_TIMEOUT;
use crate::bounded_command::GIT_TRANSFER_TIMEOUT;
use crate::bounded_command::ensure_git_success;
use crate::bounded_command::git_command;
use crate::bounded_command::git_transfer_command;
use crate::bounded_command::run_command;
use crate::marketplace::git::git_path_arg;
use std::path::Path;
use std::process::Command;
use std::process::Output;
use std::time::Duration;

const OPENAI_PLUGINS_GIT_URL: &str = "https://github.com/openai/plugins.git";
const CURATED_PLUGINS_FETCH_REF: &str = "refs/codex/curated-sync";

pub(super) fn sync_openai_plugins_repo_via_git(
    refresh: &Refresh<'_>,
    git_binary: &Path,
) -> Result<String, SyncError> {
    let repo_path = git_path_arg(&curated_plugins_repo_path(refresh.home));
    let remote_sha = git_ls_remote_head_sha(git_binary, refresh.deadline)?;
    let has_local_commit = {
        let _publication = lock_publication_until(refresh.home, false, refresh.deadline)?;
        let is_current = committed_revision(refresh.home)?.as_deref() == Some(remote_sha.as_str());
        if !repo_path.join(".git").is_dir() {
            // A snapshot from an archive has no Git data.
            if is_current {
                return Ok(remote_sha);
            }
            false
        } else {
            match git_head_sha(&repo_path, git_binary, refresh.deadline) {
                Ok(head) if is_current && head == remote_sha => return Ok(remote_sha),
                Ok(_) => true,
                Err(SyncError::Transport(_)) => false,
                Err(err) => return Err(err),
            }
        }
    };

    let staged_repo_dir = refresh.prepare_staging(&repo_path)?;
    let staged_path = git_path_arg(staged_repo_dir.path());
    run_staging_git(
        &staged_path,
        git_binary,
        &["init"],
        "git init curated plugins repo",
        refresh.deadline,
    )?;

    if has_local_commit {
        let _publication = lock_publication_until(refresh.home, false, refresh.deadline)?;
        // Reuse the prior commit for negotiation without modifying the live checkout.
        fetch_curated_plugins_commit_from(
            &staged_path,
            &repo_path,
            "HEAD",
            git_binary,
            "git seed curated plugins staging checkout",
            refresh.deadline,
        )?;
    }
    fetch_curated_plugins_commit_from(
        &staged_path,
        OPENAI_PLUGINS_GIT_URL.as_ref(),
        &remote_sha,
        git_binary,
        "git fetch curated plugins repo",
        refresh.deadline,
    )?;

    run_staging_git(
        &staged_path,
        git_binary,
        &["reset", "--hard", CURATED_PLUGINS_FETCH_REF],
        "git reset curated plugins repo",
        refresh.deadline,
    )?;
    run_staging_git(
        &staged_path,
        git_binary,
        &["clean", "-fdx"],
        "git clean curated plugins repo",
        refresh.deadline,
    )?;
    let fetched_sha = git_head_sha(&staged_path, git_binary, refresh.deadline)?;
    if fetched_sha != remote_sha {
        return Err(SyncError::Transport(format!(
            "curated plugins fetch HEAD mismatch: expected {remote_sha}, got {fetched_sha}"
        )));
    }

    ensure_marketplace_manifest_exists(staged_repo_dir.path())?;
    activate_curated_repo(refresh, staged_repo_dir, &remote_sha)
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
    let mut command = git_transfer_command(git_binary);
    command
        .arg("-C")
        .arg(repo_path)
        .args(["fetch", "--depth", "1", "--no-tags"])
        .arg(source)
        .arg(fetch_refspec);
    run_curated_git_within(GIT_TRANSFER_TIMEOUT, &mut command, context, deadline, false).map(|_| ())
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
    run_curated_git_within(GIT_COMMAND_TIMEOUT, command, context, deadline, local_checkout)
}

fn run_curated_git_within(
    timeout: Duration,
    command: &mut Command,
    context: &str,
    deadline: Deadline,
    local_checkout: bool,
) -> Result<Output, SyncError> {
    deadline.remaining(context)?;
    // Git only exposes a status and diagnostic for a failed fetch, which both
    // uses the network and writes local objects. Recognize explicit local failures.
    command.env("LC_ALL", "C");
    let output = run_command(command, context, timeout, Some(deadline.0))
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
        // Named directly: Git would answer for a broken repository from one around it.
        git_command(git_binary)
            .arg("--git-dir")
            .arg(repo_path.join(".git"))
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
