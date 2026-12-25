//! Owns finding rollouts whose offloaded payload may match.

use std::collections::HashMap;
use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use futures::StreamExt;
use serde_json::Value;
use tokio::io::AsyncRead;

use crate::compression;
use crate::payload_artifact;
use super::add_search_patterns;
use super::drain_and_check_empty;
use super::json_stream::RipgrepMatchStream;
use super::json_stream::RipgrepSearch;
use super::ripgrep_path;
use super::rollout_ripgrep_command;
use super::search_ripgrep_command;
use super::super::MAX_CONCURRENT_SEARCH_READS;

// Leave headroom for the query and the executable in Windows' command line.
const PAYLOAD_ARGUMENT_BYTES: usize = 12 * 1024;

type PlainPayloads = HashMap<PathBuf, HashSet<(PathBuf, u64)>>;

#[derive(Default)]
struct PayloadMembership {
    plain_bodies: PlainPayloads,
    inspect: HashSet<PathBuf>,
}

impl PayloadMembership {
    fn record(&mut self, path: PathBuf, line: &str) {
        let Ok(reference) = serde_json::from_str::<Value>(line) else {
            self.inspect.insert(path);
            return;
        };
        if reference["type"] != payload_artifact::KIND {
            return;
        }
        let payload = &reference["payload"];
        if let Some(fields) = payload.as_object()
            && fields.len() == 3
            && let Some(hash) = payload["sha256"].as_str()
            && hash.len() == 64
            && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            && let Some(bytes) = payload["bytes"].as_u64()
            && payload["item_type"].is_string()
        {
            let body = payload_artifact::root(&path).join(format!("{hash}.json"));
            self.plain_bodies
                .entry(body)
                .or_default()
                .insert((path, bytes));
        } else {
            // The canonical reader must resolve chunks (including a match
            // spanning blocks), unknown representations, or malformed stubs.
            self.inspect.insert(path);
        }
    }
}

pub(in crate::search) async fn selected_payload_candidates(
    rg_command: &Path,
    root: &Path,
    json_search_term: &str,
) -> io::Result<Option<HashSet<PathBuf>>> {
    let mut command = rollout_ripgrep_command(rg_command);
    command
        .arg("--fixed-strings")
        .arg("-e")
        .arg(payload_artifact::KIND)
        .arg("--")
        .arg(root);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("ripgrep membership stdout was not captured"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("ripgrep membership stderr was not captured"))?;
    let (membership, stderr_is_empty, status) = tokio::try_join!(
        read_payload_membership(stdout, root),
        drain_and_check_empty(stderr),
        child.wait(),
    )?;
    let Some(PayloadMembership {
        plain_bodies,
        mut inspect,
    }) = membership.and_then(|run| run.confirmed(status, stderr_is_empty))
    else {
        // Partial membership cannot establish a negative body match.
        return Ok(None);
    };

    let mut bodies = plain_bodies.into_iter().peekable();
    let batches = std::iter::from_fn(move || {
        let first = bodies.next()?;
        let mut remaining = PAYLOAD_ARGUMENT_BYTES.saturating_sub(payload_argument_bytes(&first.0));
        let mut batch = HashMap::from([first]);
        while let Some((body, owners)) =
            bodies.next_if(|(path, _)| payload_argument_bytes(path) <= remaining)
        {
            remaining -= payload_argument_bytes(&body);
            batch.insert(body, owners);
        }
        Some(batch)
    });
    let mut candidates = futures::stream::iter(batches)
        .map(|batch| search_payload_batch(rg_command, json_search_term, batch))
        .buffered(MAX_CONCURRENT_SEARCH_READS);
    while let Some(candidates) = candidates.next().await {
        inspect.extend(candidates?);
    }
    Ok(Some(inspect))
}

fn payload_argument_bytes(path: &Path) -> usize {
    // Includes separators and quoting; encoded bytes also bound Windows code units.
    path.as_os_str().len() + 3
}

async fn read_payload_membership(
    stdout: impl AsyncRead + Unpin,
    root: &Path,
) -> io::Result<Option<RipgrepSearch<PayloadMembership>>> {
    let mut matches = RipgrepMatchStream::new(stdout);
    let mut membership = PayloadMembership::default();
    while let Some(data) = matches.next_match().await? {
        let (Some(path), Some(line)) = (
            ripgrep_path(data.path.get("text").and_then(Value::as_str), root),
            data.lines.get("text").and_then(Value::as_str),
        ) else {
            matches.reject();
            break;
        };
        let line = match line.strip_suffix('\n') {
            Some(line) => line.strip_suffix('\r').unwrap_or(line),
            None => line,
        };
        if payload_artifact::may_be_reference(line)
            && let Some(file) = compression::RolloutFile::from_path_async(path).await
        {
            membership.record(file.into_path(), line);
        }
    }
    matches.finish(membership).await
}

async fn search_payload_batch(
    rg_command: &Path,
    json_search_term: &str,
    bodies: PlainPayloads,
) -> io::Result<HashSet<PathBuf>> {
    // Do not give rg a symlink or directory from a corrupt selector. A missing
    // or suspicious object stays a candidate for canonical error handling.
    let (regular, mut inspect) = tokio::task::spawn_blocking(move || {
        let mut regular = HashMap::new();
        let mut inspect = HashSet::new();
        for (path, owners) in bodies {
            if std::fs::symlink_metadata(&path).is_ok_and(|metadata| {
                metadata.is_file() && owners.iter().all(|(_, bytes)| *bytes == metadata.len())
            }) {
                regular.insert(path, owners);
            } else {
                inspect.extend(owners.into_iter().map(|(path, _)| path));
            }
        }
        (regular, inspect)
    })
    .await
    .map_err(io::Error::other)?;
    if regular.is_empty() {
        return Ok(inspect);
    }

    let mut command = search_ripgrep_command(rg_command);
    command
        .arg("--files-with-matches")
        .arg("--null")
        .arg("--ignore-case")
        .arg("--max-depth=0");
    add_search_patterns(&mut command, json_search_term);
    command.arg("--").args(regular.keys());
    let matches = match command.output().await {
        Ok(output)
            if output.stderr.is_empty()
                && (output.status.success() && !output.stdout.is_empty()
                    || output.status.code() == Some(1) && output.stdout.is_empty()) =>
        {
            payload_batch_matches(&output.stdout, &regular)
        }
        _ => None,
    };
    if let Some(matches) = matches {
        inspect.extend(matches);
    } else {
        // Failed or unrecognized rg output broadens only this selected batch.
        inspect.extend(regular.into_values().flatten().map(|(path, _)| path));
    }
    Ok(inspect)
}

fn payload_batch_matches(
    stdout: &[u8],
    owners: &PlainPayloads,
) -> Option<HashSet<PathBuf>> {
    let mut candidates = HashSet::new();
    if stdout.is_empty() {
        return Some(candidates);
    }
    // NUL framing permits newlines in a parent directory. Non-UTF-8
    // membership paths already route to the native rollout scan.
    let paths = stdout.strip_suffix(b"\0")?;
    for path in paths.split(|byte| *byte == 0) {
        let path = Path::new(std::str::from_utf8(path).ok()?);
        candidates.extend(owners.get(path)?.iter().map(|(path, _)| path.clone()));
    }
    Some(candidates)
}
