//! Owns resolving a marketplace ref and checking out exactly that commit.
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;

use crate::bounded_command::GIT_COMMAND_TIMEOUT;
use crate::bounded_command::GIT_TRANSFER_TIMEOUT;
use crate::bounded_command::ensure_git_success;
use crate::bounded_command::run_command_with_timeout;

const REF_NOT_FOUND: &str = "requested marketplace ref was not found";
const REF_KEEPS_CHANGING: &str = "marketplace ref keeps changing during the download";
const FETCH_REVISION: &str = "git fetch marketplace revision";

pub(crate) fn resolve_git_revision(
    source: &str,
    ref_name: Option<&str>,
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
    let output = run_checked_git(&mut command, "git ls-remote marketplace source")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let refs = stdout
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(revision, name)| (name, revision))
        .collect::<std::collections::BTreeMap<_, _>>();
    let commit = |name: &str| {
        refs.get(format!("{name}^{{}}").as_str())
            .or_else(|| refs.get(name))
            .copied()
    };
    let matches = candidates
        .iter()
        .filter_map(|candidate| Some((candidate.as_str(), commit(candidate)?)))
        .collect::<Vec<_>>();
    let [(selected, revision), others @ ..] = matches.as_slice() else {
        return Err(REF_NOT_FOUND.to_string());
    };
    // A branch and a tag may share a name. That matters only if they differ.
    if others.iter().any(|(_, other)| other != revision) {
        let choices = matches
            .iter()
            .map(|(name, revision)| format!("`{name}` ({revision})"))
            .collect::<Vec<_>>()
            .join(" or ");
        return Err(format!("marketplace ref `{ref_name}` is ambiguous; use {choices}"));
    }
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
) -> Result<String, String> {
    let (revision, resolved_ref) = resolve_git_revision(source, ref_name)?;
    acquire_git_revision(source, resolved_ref.as_deref(), &revision, sparse_paths, destination)
}

/// Returns the commit that was checked out. It differs from `revision` if the
/// ref moved after the caller resolved it.
pub(crate) fn acquire_git_revision(
    source: &str,
    resolved_ref: Option<&str>,
    revision: &str,
    sparse_paths: &[String],
    destination: &Path,
) -> Result<String, String> {
    if !is_full_git_sha(revision) {
        return Err("invalid requested marketplace commit".to_string());
    }
    let git_destination = git_path_arg(destination);
    let mut init = git_command();
    init.arg("init")
        .arg(if revision.len() == 64 { "--object-format=sha256" } else { "--object-format=sha1" })
        .arg("--").arg(&git_destination);
    run_checked_git(&mut init, "git initialize marketplace checkout")?;
    run_checked_git(
        git_command().arg("-C").arg(&git_destination)
            .args(["remote", "add", "--", "origin"]).arg(source),
        "git configure marketplace remote",
    )?;

    let sparse = !sparse_paths.is_empty();
    if sparse {
        // Keep lazy acquisition of selected blobs for sparse marketplaces.
        // The remote can decline filtering; Git retains its ordinary fallback.
        for (key, value) in [
            ("remote.origin.promisor", "true"),
            ("remote.origin.partialclonefilter", "blob:none"),
        ] {
            run_checked_git(
                git_command().arg("-C").arg(&git_destination).args(["config", "--local", key, value]),
                "git configure sparse marketplace object acquisition",
            )?;
        }
    }

    let mut revision = revision.to_ascii_lowercase();
    let mut movable_ref = resolved_ref;
    let commit = loop {
        fetch_git_revision(&git_destination, resolved_ref, &revision, sparse)?;
        // Verify the acquired commit before checkout: a moved ref cannot
        // silently replace the already selected marketplace revision.
        let output = run_checked_git(
            git_command()
                .arg("-C")
                .arg(&git_destination)
                .args(["rev-parse", "--verify", "--end-of-options"])
                .arg(if resolved_ref.is_some() { "FETCH_HEAD^{commit}".into() } else { format!("{revision}^{{commit}}") }),
            "git resolve marketplace commit",
        )?;
        let commit = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if is_full_git_sha(&commit) && commit.eq_ignore_ascii_case(&revision) {
            break commit;
        }
        // Nothing is checked out yet, so select the ref's new commit, once.
        let Some(moved_ref) = movable_ref.take() else {
            return Err(REF_KEEPS_CHANGING.to_string());
        };
        (revision, _) = resolve_git_revision(source, Some(moved_ref))?;
    };

    // Both commands may still download the selected blobs of a sparse checkout.
    if sparse {
        run_git_transfer(
            git_transfer_command()
                .arg("-C")
                .arg(&git_destination)
                .args(["sparse-checkout", "set", "--"])
                .args(sparse_paths),
            "git sparse-checkout marketplace source",
        )?;
    }
    run_git_transfer(
        git_transfer_command()
            .arg("-C")
            .arg(&git_destination)
            .args(["checkout", "--detach"])
            .arg(commit)
            .arg("--"),
        "git checkout marketplace ref",
    )?;
    git_worktree_revision(&git_destination)
}

fn fetch_git_revision(
    git_destination: &Path,
    resolved_ref: Option<&str>,
    revision: &str,
    sparse: bool,
) -> Result<(), String> {
    let fetch = |selector: &str, shallow: bool| {
        let mut command = git_transfer_command();
        command.arg("-C").arg(git_destination).arg("fetch").arg("--no-tags");
        if shallow {
            command.arg("--depth=1");
        }
        if sparse {
            command.arg("--filter=blob:none");
        }
        command.args(["--", "origin"]).arg(selector);
        run_command_with_timeout(&mut command, FETCH_REVISION, GIT_TRANSFER_TIMEOUT)
    };
    if fetch(revision, true)?.status.success() {
        return Ok(());
    }
    // A server may deny direct OID fetches. Fetch the named ref instead; the
    // caller compares its peeled commit to the originally selected revision.
    let selector = resolved_ref.unwrap_or(revision);
    if selector != revision && fetch(selector, true)?.status.success() {
        return Ok(());
    }
    let fallback = fetch(selector, false)?;
    if !fallback.status.success() && resolved_ref.is_none() {
        // Some servers deny every direct OID fetch; a reachable commit
        // then arrives with the whole history.
        let mut history = git_transfer_command();
        history.arg("-C").arg(git_destination).args(["fetch", "--no-tags", "--"])
            .arg("origin")
            .args(["+refs/heads/*:refs/remotes/origin/*", "+refs/tags/*:refs/tags/*"]);
        return run_git_transfer(&mut history, "git fetch marketplace history fallback");
    }
    ensure_git_success(&fallback, FETCH_REVISION)
}

fn git_worktree_revision(destination: &Path) -> Result<String, String> {
    let output = run_checked_git(
        git_command()
            .arg("-C")
            .arg(destination)
            .args(["rev-parse", "--verify", "HEAD^{commit}"]),
        "git rev-parse marketplace revision",
    )?;

    let revision = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if revision.is_empty() {
        Err("git rev-parse returned empty revision for marketplace source".to_string())
    } else {
        Ok(revision)
    }
}

pub(crate) fn is_full_git_sha(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn git_command() -> Command {
    crate::bounded_command::git_command("git")
}

fn git_transfer_command() -> Command {
    crate::bounded_command::git_transfer_command("git")
}

/// Git does not accept every argument in the `\\?\` form that `canonicalize` returns.
pub(crate) fn git_path_arg(path: &Path) -> PathBuf {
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

fn run_checked_git(command: &mut Command, context: &str) -> Result<Output, String> {
    let output = run_command_with_timeout(command, context, GIT_COMMAND_TIMEOUT)?;
    ensure_git_success(&output, context)?;
    Ok(output)
}

fn run_git_transfer(command: &mut Command, context: &str) -> Result<(), String> {
    let output = run_command_with_timeout(command, context, GIT_TRANSFER_TIMEOUT)?;
    ensure_git_success(&output, context)
}
