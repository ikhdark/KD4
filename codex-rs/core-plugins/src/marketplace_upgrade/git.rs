use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::time::Duration;

use crate::startup_sync::run_git_command_with_timeout;

pub(super) fn resolve_git_revision(
    source: &str,
    ref_name: Option<&str>,
    timeout: Duration,
) -> Result<(String, Option<String>), String> {
    if let Some(ref_name) = ref_name
        && is_full_git_sha(ref_name)
    {
        return Ok((ref_name.to_ascii_lowercase(), None));
    }

    let ref_name = ref_name.unwrap_or("HEAD");
    let candidates = if ref_name == "HEAD" || ref_name.starts_with("refs/") {
        vec![ref_name.to_string()]
    } else {
        vec![
            format!("refs/heads/{ref_name}"),
            format!("refs/tags/{ref_name}"),
        ]
    };
    let mut command = git_command();
    command.arg("ls-remote").arg("--").arg(source);
    for candidate in &candidates {
        command.arg(candidate);
        if candidate.starts_with("refs/tags/") {
            command.arg(format!("{candidate}^{{}}"));
        }
    }
    let output =
        run_git_command_with_timeout(&mut command, "git ls-remote marketplace source", timeout)?;
    ensure_git_success(&output, "git ls-remote marketplace source")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let refs = stdout
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(revision, name)| (name, revision))
        .collect::<std::collections::BTreeMap<_, _>>();
    let matches = candidates
        .iter()
        .filter(|candidate| refs.contains_key(candidate.as_str()))
        .collect::<Vec<_>>();
    let selected = match matches.as_slice() {
        [selected] => selected.as_str(),
        [] => return Err("requested marketplace ref was not found".to_string()),
        _ => {
            return Err("ambiguous marketplace ref; specify refs/heads/ or refs/tags/".to_string());
        }
    };
    let revision = refs
        .get(format!("{selected}^{{}}").as_str())
        .or_else(|| refs.get(selected))
        .ok_or_else(|| "requested marketplace ref was not found".to_string())?;
    if !is_full_git_sha(revision) {
        return Err("git ls-remote returned an invalid marketplace revision".to_string());
    }
    Ok((revision.to_ascii_lowercase(), Some(selected.to_string())))
}

pub(crate) fn clone_git_source(
    source: &str,
    ref_name: Option<&str>,
    sparse_paths: &[String],
    destination: &Path,
    timeout: Duration,
) -> Result<String, String> {
    let (revision, resolved_ref) = resolve_git_revision(source, ref_name, timeout)?;
    acquire_git_revision(source, resolved_ref.as_deref(), &revision, sparse_paths, destination, timeout)
}

pub(super) fn acquire_git_revision(
    source: &str,
    resolved_ref: Option<&str>,
    revision: &str,
    sparse_paths: &[String],
    destination: &Path,
    timeout: Duration,
) -> Result<String, String> {
    if !is_full_git_sha(revision) {
        return Err("invalid requested marketplace commit".to_string());
    }
    let git_destination = git_path_arg(destination);
    let mut init = git_command();
    init.arg("init")
        .arg(if revision.len() == 64 { "--object-format=sha256" } else { "--object-format=sha1" })
        .arg("--").arg(&git_destination);
    let output = run_git_command_with_timeout(&mut init, "git initialize marketplace checkout", timeout)?;
    ensure_git_success(&output, "git initialize marketplace checkout")?;
    let output = run_git_command_with_timeout(
        git_command().arg("-C").arg(&git_destination)
            .args(["remote", "add", "--", "origin"]).arg(source),
        "git configure marketplace remote",
        timeout,
    )?;
    ensure_git_success(&output, "git configure marketplace remote")?;

    let sparse = !sparse_paths.is_empty();
    if sparse {
        // Keep lazy acquisition of selected blobs for sparse marketplaces.
        // The remote can decline filtering; Git retains its ordinary fallback.
        for (key, value) in [
            ("remote.origin.promisor", "true"),
            ("remote.origin.partialclonefilter", "blob:none"),
        ] {
            let output = run_git_command_with_timeout(
                git_command().arg("-C").arg(&git_destination).args(["config", "--local", key, value]),
                "git configure sparse marketplace object acquisition",
                timeout,
            )?;
            ensure_git_success(&output, "git configure sparse marketplace object acquisition")?;
        }
    }

    let fetch = |selector: &str, shallow: bool| {
        let mut command = git_command();
        command.arg("-C").arg(&git_destination).arg("fetch").arg("--no-tags");
        if shallow {
            command.arg("--depth=1");
        }
        if sparse {
            command.arg("--filter=blob:none");
        }
        command.args(["--", "origin"]).arg(selector);
        run_git_command_with_timeout(&mut command, "git fetch marketplace revision", timeout)
    };
    let exact = fetch(revision, true)?;
    if !exact.status.success() {
        // A server may deny direct OID fetches. Fetch the named ref instead,
        // then compare its peeled commit to the originally selected revision.
        let selector = resolved_ref.unwrap_or(revision);
        let targeted = if selector != revision { fetch(selector, true)? } else { exact };
        if !targeted.status.success() {
            let fallback = fetch(selector, false)?;
            if !fallback.status.success() && resolved_ref.is_none() {
                // Preserve the historical ability to select a reachable
                // commit on servers that deny all direct OID fetches.
                let mut history = git_command();
                history.arg("-C").arg(&git_destination).args(["fetch", "--no-tags", "--"])
                    .arg("origin")
                    .args(["+refs/heads/*:refs/remotes/origin/*", "+refs/tags/*:refs/tags/*"]);
                let history = run_git_command_with_timeout(&mut history, "git fetch marketplace history fallback", timeout)?;
                ensure_git_success(&history, "git fetch marketplace history fallback")?;
            } else {
                ensure_git_success(&fallback, "git fetch marketplace revision")?;
            }
        }
    }

    if !sparse_paths.is_empty() {
        let output = run_git_command_with_timeout(
            git_command()
                .arg("-C")
                .arg(&git_destination)
                .args(["sparse-checkout", "set", "--"])
                .args(sparse_paths),
            "git sparse-checkout marketplace source",
            timeout,
        )?;
        ensure_git_success(&output, "git sparse-checkout marketplace source")?;
    }
    {
        // Verify the acquired commit before checkout: a moved ref cannot
        // silently replace the already selected marketplace revision.
        let output = run_git_command_with_timeout(
            git_command()
                .arg("-C")
                .arg(&git_destination)
                .args(["rev-parse", "--verify", "--end-of-options"])
                .arg(if resolved_ref.is_some() { "FETCH_HEAD^{commit}".into() } else { format!("{revision}^{{commit}}") }),
            "git resolve marketplace commit",
            timeout,
        )?;
        ensure_git_success(&output, "git resolve marketplace commit")?;
        let commit = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !is_full_git_sha(&commit) || !commit.eq_ignore_ascii_case(revision) {
            return Err("marketplace ref changed before checkout; retry the operation".to_string());
        }
        let output = run_git_command_with_timeout(
            git_command()
                .arg("-C")
                .arg(&git_destination)
                .args(["checkout", "--detach"])
                .arg(commit)
                .arg("--"),
            "git checkout marketplace ref",
            timeout,
        )?;
        ensure_git_success(&output, "git checkout marketplace ref")?;
    }
    git_worktree_revision(&git_destination, timeout)
}

fn git_worktree_revision(destination: &Path, timeout: Duration) -> Result<String, String> {
    let output = run_git_command_with_timeout(
        git_command()
            .arg("-C")
            .arg(destination)
            .args(["rev-parse", "--verify", "HEAD^{commit}"]),
        "git rev-parse marketplace revision",
        timeout,
    )?;
    ensure_git_success(&output, "git rev-parse marketplace revision")?;

    let revision = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if revision.is_empty() {
        Err("git rev-parse returned empty revision for marketplace source".to_string())
    } else {
        Ok(revision)
    }
}

fn is_full_git_sha(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn git_command() -> Command {
    let mut command = Command::new("git");
    for name in crate::startup_sync::REPOSITORY_LOCAL_GIT_ENVIRONMENT_VARIABLES {
        command.env_remove(name);
    }
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0");
    command
}

fn git_path_arg(path: &Path) -> PathBuf {
    path.to_str()
        .and_then(strip_windows_verbatim_path_prefix)
        .map(PathBuf::from)
        .unwrap_or_else(|| path.to_path_buf())
}

fn strip_windows_verbatim_path_prefix(path: &str) -> Option<String> {
    let stripped = path.strip_prefix(r"\\?\")?;
    let stripped = stripped
        .strip_prefix(r"UNC\")
        .map(|unc_path| format!(r"\\{unc_path}"))
        .unwrap_or_else(|| stripped.to_string());
    Some(stripped)
}

fn ensure_git_success(output: &Output, context: &str) -> Result<(), String> {
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if stderr.is_empty() {
        Err(format!("{context} failed with status {}", output.status))
    } else {
        Err(format!(
            "{context} failed with status {}: {stderr}",
            output.status
        ))
    }
}
