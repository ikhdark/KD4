use std::collections::HashMap;
use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::process::Stdio;

use futures::StreamExt;
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::BufReader;
use tokio::process::Command;

use crate::compression;
use crate::payload_artifact;

use super::MAX_CONCURRENT_SEARCH_READS;
use super::RolloutSearchMatches;
use super::SearchDetail;
use super::content_match_preview;
use super::insert_rollout_match;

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

pub(super) async fn selected_payload_candidates(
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

pub(super) async fn ripgrep_rollout_paths(
    rg_command: &Path,
    root: &Path,
    json_search_term: &str,
    search_term: &Regex,
    detail: SearchDetail,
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
    let read_matches = read_ripgrep_rollout_matches(stdout, root, search_term, detail);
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
    detail: SearchDetail,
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
            parse_ripgrep_rollout_match(data, root, search_term, detail).await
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

struct RipgrepSearch<T> {
    results: T,
    had_matches: bool,
}

impl<T> RipgrepSearch<T> {
    fn confirmed(self, status: ExitStatus, stderr_is_empty: bool) -> Option<T> {
        let expected_code = if self.had_matches { 0 } else { 1 };
        (stderr_is_empty && status.code() == Some(expected_code)).then_some(self.results)
    }
}

struct RipgrepMatchStream<R> {
    reader: BufReader<R>,
    line: String,
    coverage: Option<RipgrepJsonCoverage>,
}

impl<R: AsyncRead + Unpin> RipgrepMatchStream<R> {
    fn new(stdout: R) -> Self {
        Self {
            reader: BufReader::new(stdout),
            line: String::new(),
            coverage: Some(RipgrepJsonCoverage::default()),
        }
    }

    async fn next_match(&mut self) -> io::Result<Option<RipgrepMatchData>> {
        while let Some(coverage) = self.coverage.as_mut() {
            self.line.clear();
            if self.reader.read_line(&mut self.line).await? == 0 {
                return Ok(None);
            }
            match coverage.record_line(&self.line) {
                Ok(Some(data)) => return Ok(Some(data)),
                Ok(None) => {}
                Err(()) => self.reject(),
            }
        }
        Ok(None)
    }

    fn reject(&mut self) {
        self.coverage = None;
    }

    async fn finish<T>(mut self, results: T) -> io::Result<Option<RipgrepSearch<T>>> {
        let Some(coverage) = self.coverage else {
            // Drain rejected output so the subprocess and both pipes can settle.
            tokio::io::copy(&mut self.reader, &mut tokio::io::sink()).await?;
            return Ok(None);
        };
        Ok(coverage.finish(results))
    }
}

#[derive(Default)]
struct RipgrepJsonCoverage {
    open_file: Option<(Value, bool)>,
    matched_lines: u64,
    matched_files: u64,
    summary: Option<RipgrepSummaryStats>,
}

impl RipgrepJsonCoverage {
    fn record_line(&mut self, line: &str) -> Result<Option<RipgrepMatchData>, ()> {
        if self.summary.is_some() || !line.ends_with('\n') {
            return Err(());
        }
        match serde_json::from_str::<RipgrepEvent>(line).map_err(|_| ())? {
            RipgrepEvent::Begin { path } if self.open_file.is_none() => {
                self.open_file = Some((path, false));
            }
            RipgrepEvent::Match(data) => {
                let (path, matched) = self.open_file.as_mut().ok_or(())?;
                if *path != data.path
                    || data
                        .lines
                        .get("text")
                        .or_else(|| data.lines.get("bytes"))
                        .and_then(Value::as_str)
                        .is_none()
                {
                    return Err(());
                }
                *matched = true;
                self.matched_lines += 1;
                return Ok(Some(data));
            }
            RipgrepEvent::End { path } => {
                let (begin_path, matched) = self.open_file.take().ok_or(())?;
                if !matched || begin_path != path {
                    return Err(());
                }
                self.matched_files += 1;
            }
            RipgrepEvent::Summary { stats } if self.open_file.is_none() => {
                self.summary = Some(stats);
            }
            _ => return Err(()),
        }
        Ok(None)
    }

    fn finish<T>(self, results: T) -> Option<RipgrepSearch<T>> {
        let stats = self.summary?;
        let had_matches = self.matched_lines != 0;
        // Validate the raw stream before rollout filtering. A capped search can
        // emit one line with several matching occurrences, and a valid empty
        // scope can report zero searches.
        (stats.matched_lines == self.matched_lines
            && stats.searches_with_match == self.matched_files
            && stats.searches >= self.matched_files
            && stats.matches >= self.matched_lines
            && (stats.matches != 0) == had_matches)
            .then_some(RipgrepSearch {
                results,
                had_matches,
            })
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
enum RipgrepEvent {
    Begin { path: Value },
    Match(RipgrepMatchData),
    End { path: Value },
    Summary { stats: RipgrepSummaryStats },
}

#[derive(Deserialize)]
struct RipgrepSummaryStats {
    searches: u64,
    searches_with_match: u64,
    matched_lines: u64,
    matches: u64,
}

// Deserialize only the fields search consumes. In particular, skip submatches
// without allocating a JSON tree for their per-match details.
#[derive(Deserialize)]
struct RipgrepMatchData {
    path: Value,
    lines: Value,
}

async fn parse_ripgrep_rollout_match(
    data: RipgrepMatchData,
    root: &Path,
    search_term: &Regex,
    detail: SearchDetail,
) -> Option<(PathBuf, Option<String>)> {
    let path = ripgrep_path(data.path.get("text").and_then(Value::as_str), root)?;
    let path = compression::RolloutFile::from_path_async(path)
        .await?
        .into_path();
    let snippet = data
        .lines
        .get("text")
        .and_then(Value::as_str)
        .and_then(|jsonl_line| content_match_preview(jsonl_line, search_term, detail));
    Some((path, snippet))
}
