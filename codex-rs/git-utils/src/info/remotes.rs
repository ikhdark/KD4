//! Owns listing a repository's configured remotes.

use std::collections::BTreeMap;
use std::path::Path;

use super::command::run_git_command_with_timeout;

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

pub(super) async fn get_git_remotes(cwd: &Path) -> Option<Vec<String>> {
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
