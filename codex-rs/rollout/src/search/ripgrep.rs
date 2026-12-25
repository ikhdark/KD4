//! Runs ripgrep over plain rollouts and returns proven matches.

mod json_stream;
mod payload_candidates;

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;

use regex::Regex;
use serde_json::Value;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::compression;

use super::RolloutSearchMatches;
use super::content_match_preview;
use super::insert_rollout_match;
pub(super) use payload_candidates::selected_payload_candidates;
use json_stream::RipgrepMatchData;
use json_stream::RipgrepMatchStream;
use json_stream::RipgrepSearch;

// A query may only appear after JSON decoding or assembling message parts.
// Keep alternative slash/Unicode escapes and multi-text records as candidates;
// the match still has to be proved against the raw text or the decoded preview.
const ALTERNATE_JSON_ESCAPE: &str = r"\\(?:u|/)";
const MULTIPLE_TEXT_FIELDS: &str = r#""(?:text|refusal)".*"(?:text|refusal)""#;

fn add_search_patterns(command: &mut Command, json_search_term: &str) {
    command
        .arg("-e")
        .arg(regex::escape(json_search_term))
        .arg("-e")
        .arg(ALTERNATE_JSON_ESCAPE)
        .arg("-e")
        .arg(MULTIPLE_TEXT_FIELDS);
}

pub(super) async fn ripgrep_rollout_paths(
    rg_command: &Path,
    root: &Path,
    json_search_term: &str,
    search_term: &Regex,
) -> io::Result<Option<RolloutSearchMatches>> {
    let mut command = rollout_ripgrep_command(rg_command);
    command.arg("--max-count=1").arg("--ignore-case");
    add_search_patterns(&mut command, json_search_term);
    command.arg("--").arg(root);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("ripgrep rollout search stdout was not captured"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("ripgrep rollout search stderr was not captured"))?;
    let read_matches = read_ripgrep_rollout_matches(stdout, root, search_term);
    let drain_stderr = drain_and_check_empty(stderr);
    let wait_for_exit = child.wait();
    let (matches, stderr_is_empty, status) =
        tokio::try_join!(read_matches, drain_stderr, wait_for_exit)?;

    if !status.success() && (status.code() != Some(1) || !stderr_is_empty) {
        return Err(io::Error::other(format!(
            "ripgrep rollout search failed under {}",
            root.display()
        )));
    }

    Ok(matches.and_then(|run| run.confirmed(status, stderr_is_empty)))
}

fn search_ripgrep_command(rg_command: &Path) -> Command {
    let mut command = Command::new(rg_command);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    command
        .arg("--no-config")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

fn rollout_ripgrep_command(rg_command: &Path) -> Command {
    let mut command = search_ripgrep_command(rg_command);
    command
        .arg("--json")
        .arg("--no-ignore")
        // Match the canonical walk, including hidden subdirectories and
        // valid JSONL records after a damaged line containing NUL.
        .arg("--hidden")
        .arg("--text")
        .arg("--glob")
        .arg("*.jsonl");
    command
}

fn ripgrep_path(path: Option<&str>, root: &Path) -> Option<PathBuf> {
    let path = PathBuf::from(path?);
    Some(if path.is_absolute() {
        path
    } else {
        root.join(path)
    })
}

async fn read_ripgrep_rollout_matches(
    stdout: impl AsyncRead + Unpin,
    root: &Path,
    search_term: &Regex,
) -> io::Result<Option<RipgrepSearch<RolloutSearchMatches>>> {
    let mut matches = RipgrepMatchStream::new(stdout);
    let mut results = HashMap::new();
    while let Some(data) = matches.next_match().await? {
        if data.path.get("text").and_then(Value::as_str).is_none() {
            // For example, ripgrep sends bytes instead of text for non-UTF-8
            // paths. The native directory walk can open those names losslessly.
            matches.reject();
            break;
        }
        if let Some((path, snippet)) =
            parse_ripgrep_rollout_match(data, root, search_term).await
        {
            insert_rollout_match(&mut results, path, snippet);
        }
    }
    matches.finish(results).await
}

async fn drain_and_check_empty(mut reader: impl AsyncRead + Unpin) -> io::Result<bool> {
    let mut first_byte = [0_u8; 1];
    if reader.read(&mut first_byte).await? == 0 {
        return Ok(true);
    }

    let mut sink = tokio::io::sink();
    tokio::io::copy(&mut reader, &mut sink).await?;
    Ok(false)
}

async fn parse_ripgrep_rollout_match(
    data: RipgrepMatchData,
    root: &Path,
    search_term: &Regex,
) -> Option<(PathBuf, Option<String>)> {
    let path = ripgrep_path(data.path.get("text").and_then(Value::as_str), root)?;
    let path = compression::RolloutFile::from_path_async(path)
        .await?
        .into_path();
    let snippet = data
        .lines
        .get("text")
        .and_then(Value::as_str)
        .and_then(|jsonl_line| content_match_preview(jsonl_line, search_term));
    Some((path, snippet))
}
