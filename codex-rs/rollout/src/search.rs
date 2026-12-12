use std::collections::HashMap;
use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::process::Stdio;
use std::time::Instant;

use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::RolloutLine;
use codex_protocol::protocol::strip_user_message_prefix;
use codex_protocol::user_input::UserInput;
use futures::StreamExt;
use regex::Regex;
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::BufReader;
use tokio::process::Command;

use super::ARCHIVED_SESSIONS_SUBDIR;
use super::SESSIONS_SUBDIR;
use super::compression;
use super::payload_artifact;

const MAX_CONCURRENT_SEARCH_READS: usize = 4;
const MATCH_CONTEXT_BEFORE_CHARS: usize = 48;
const MATCH_CONTEXT_AFTER_CHARS: usize = 96;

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


/// Search matches keyed by the canonical `.jsonl` path for each rollout.
pub type RolloutSearchMatches = HashMap<PathBuf, Option<String>>;

#[derive(Clone, Copy)]
enum SearchDetail {
    Snippets,
    PathsOnly,
}

/// Compiled literal matchers shared by the initial scan and snippet fallback.
pub struct RolloutSearchQuery {
    json_search_term: String,
    json_matcher: Regex,
    text_matcher: Regex,
}

impl RolloutSearchQuery {
    pub fn new(search_term: &str) -> io::Result<Self> {
        let json_search_term = json_escaped_search_term(search_term)?;
        Ok(Self {
            json_matcher: case_insensitive_literal_regex(&json_search_term)?,
            text_matcher: case_insensitive_literal_regex(search_term)?,
            json_search_term,
        })
    }

    pub async fn search_matches(
        &self,
        rg_command: &Path,
        codex_home: &Path,
        archived: bool,
    ) -> io::Result<RolloutSearchMatches> {
        self.search(rg_command, codex_home, archived, SearchDetail::Snippets)
            .await
    }

    async fn search(
        &self,
        rg_command: &Path,
        codex_home: &Path,
        archived: bool,
        detail: SearchDetail,
    ) -> io::Result<RolloutSearchMatches> {
        let mut observation =
            tracing::enabled!(target: "codex_storage_search_phases", tracing::Level::TRACE)
                .then(ContentSearchObservation::new);
        let result = search_rollout_matches_with_query(
            rg_command,
            codex_home,
            archived,
            self,
            detail,
            &mut observation,
        )
        .await;
        if let Some(observation) = observation {
            observation.emit(&result);
        }
        result
    }

    pub async fn first_content_match_snippet(&self, path: &Path) -> io::Result<Option<String>> {
        let (_, snippet) = inspect_rollout_match(path, self, SearchDetail::Snippets, /* allow_missing */ false).await?;
        Ok(snippet)
    }
}

pub async fn search_rollout_paths(
    rg_command: &Path,
    codex_home: &Path,
    archived: bool,
    search_term: &str,
) -> io::Result<HashSet<PathBuf>> {
    Ok(
        RolloutSearchQuery::new(search_term)?
            .search(rg_command, codex_home, archived, SearchDetail::PathsOnly)
            .await?
            .into_keys()
            .collect(),
    )
}

pub async fn search_rollout_matches(
    rg_command: &Path,
    codex_home: &Path,
    archived: bool,
    search_term: &str,
) -> io::Result<RolloutSearchMatches> {
    RolloutSearchQuery::new(search_term)?
        .search_matches(rg_command, codex_home, archived)
        .await
}

struct ContentSearchObservation {
    started: Instant,
    payload_search_us: u64,
    plain_search_us: u64,
    payload_hydration_us: u64,
    compressed_scan_us: u64,
    fallback_scan_us: u64,
    hydration_candidates: u64,
    fallback_used: bool,
}

impl ContentSearchObservation {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            payload_search_us: 0,
            plain_search_us: 0,
            payload_hydration_us: 0,
            compressed_scan_us: 0,
            fallback_scan_us: 0,
            hydration_candidates: 0,
            fallback_used: false,
        }
    }

    fn emit(self, result: &io::Result<RolloutSearchMatches>) {
        tracing::trace!(target: "codex_storage_search_phases",
            stage = "rollout_content_search", success = result.is_ok(),
            elapsed_us = self.started.elapsed().as_micros() as u64,
            payload_search_us = self.payload_search_us, plain_search_us = self.plain_search_us,
            payload_hydration_us = self.payload_hydration_us,
            compressed_scan_us = self.compressed_scan_us, fallback_scan_us = self.fallback_scan_us,
            hydration_candidates = self.hydration_candidates, fallback_used = self.fallback_used,
            matched_rollouts = result.as_ref().map_or(0, HashMap::len) as u64);
    }
}

async fn search_rollout_matches_with_query(
    rg_command: &Path,
    codex_home: &Path,
    archived: bool,
    query: &RolloutSearchQuery,
    detail: SearchDetail,
    observation: &mut Option<ContentSearchObservation>,
) -> io::Result<RolloutSearchMatches> {
    let home = std::path::absolute(codex_home)?;
    let root = home.join(if archived {
        ARCHIVED_SESSIONS_SUBDIR
    } else {
        SESSIONS_SUBDIR
    });
    if !tokio::fs::try_exists(&root).await? {
        return Ok(HashMap::new());
    }
    let started = observation.is_some().then(Instant::now);
    let plain_matches = ripgrep_rollout_paths(
        rg_command,
        root.as_path(),
        &query.json_search_term,
        &query.text_matcher,
        detail,
    )
    .await;
    if let (Some(observation), Some(started)) = (observation.as_mut(), started) {
        observation.plain_search_us = started.elapsed().as_micros() as u64;
    }
    let Some(mut matches) = plain_matches? else {
        return scan_fallback_matches(root.as_path(), query, detail, observation).await;
    };

    // Search only bodies named by plain rollouts in this collection. Compressed
    // rollouts already resolve their own references in the canonical scan.
    let started = observation.is_some().then(Instant::now);
    let payload_candidates =
        selected_payload_candidates(rg_command, &root, &query.json_search_term).await;
    if let (Some(observation), Some(started)) = (observation.as_mut(), started) {
        observation.payload_search_us = started.elapsed().as_micros() as u64;
    }
    let Some(payload_candidates) = payload_candidates? else {
        return scan_fallback_matches(root.as_path(), query, detail, observation).await;
    };
    // A referenced match may precede the inline snippet. Inspect candidates in
    // rollout order and authenticate their bodies before accepting a match.
    matches.extend(payload_candidates.into_iter().map(|path| (path, None)));
    // Reuse ripgrep's result table. Keep owned path keys while deferring
    // payload reads until the subprocess and its pipes have settled.
    let mut hydrated_matches = Vec::new();
    {
        let measure = observation.is_some();
        let mut hydration_candidates = futures::stream::iter(
            matches.extract_if(|_, snippet| snippet.is_none()),
        )
        .map(|(path, _)| async move {
            // Ripgrep and its pipes have already settled. Bound the number of
            // open rollout readers and commit results in the original order.
            let started = measure.then(Instant::now);
            let inspected = inspect_rollout_match(&path, query, detail, /* allow_missing */ true).await;
            (path, inspected, started.map(|started| started.elapsed()))
        })
        .buffered(MAX_CONCURRENT_SEARCH_READS);
        while let Some((path, inspected, elapsed)) = hydration_candidates.next().await {
            if let (Some(observation), Some(elapsed)) = (observation.as_mut(), elapsed) {
                observation.payload_hydration_us += elapsed.as_micros() as u64;
                observation.hydration_candidates += 1;
            }
            let (matched, snippet) = inspected?;
            if matched {
                hydrated_matches.push((path, snippet));
            }
        }
    }
    matches.extend(hydrated_matches);
    let started = observation.is_some().then(Instant::now);
    let compressed_scan = scan_rollout_matches(
        root.as_path(),
        query,
        detail,
        /*compressed_only*/ true,
        &mut matches,
    )
    .await;
    if let (Some(observation), Some(started)) = (observation.as_mut(), started) {
        observation.compressed_scan_us = started.elapsed().as_micros() as u64;
    }
    compressed_scan?;
    Ok(matches)
}

async fn scan_fallback_matches(
    root: &Path,
    query: &RolloutSearchQuery,
    detail: SearchDetail,
    observation: &mut Option<ContentSearchObservation>,
) -> io::Result<RolloutSearchMatches> {
    let started = observation.is_some().then(Instant::now);
    let mut matches = HashMap::new();
    let result =
        scan_rollout_matches(root, query, detail, /*compressed_only*/ false, &mut matches).await;
    if let (Some(observation), Some(started)) = (observation.as_mut(), started) {
        observation.fallback_used = true;
        observation.fallback_scan_us = started.elapsed().as_micros() as u64;
    }
    result.map(|()| matches)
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

async fn selected_payload_candidates(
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

async fn ripgrep_rollout_paths(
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

fn insert_rollout_match(
    matches: &mut RolloutSearchMatches,
    path: PathBuf,
    snippet: Option<String>,
) {
    let existing = matches.entry(path).or_insert(None);
    if existing.is_none() {
        *existing = snippet;
    }
}

async fn scan_rollout_matches(
    root: &Path,
    query: &RolloutSearchQuery,
    detail: SearchDetail,
    compressed_only: bool,
    matches: &mut RolloutSearchMatches,
) -> io::Result<()> {
    let mut batch = Vec::with_capacity(MAX_CONCURRENT_SEARCH_READS);
    let walked = async {
        let mut dirs = vec![root.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            let mut entries = match tokio::fs::read_dir(dir).await {
                Ok(entries) => entries,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            while let Some(entry) = entries.next_entry().await? {
                let path = entry.path();
                let file_type = entry.file_type().await?;
                if file_type.is_dir() {
                    dirs.push(path);
                    continue;
                }
                if !file_type.is_file() {
                    continue;
                }
                let Some(file) = compression::RolloutFile::from_path_async(path).await else {
                    continue;
                };
                if compressed_only && !file.is_compressed() {
                    continue;
                }
                batch.push(file.into_path());
                if batch.len() == MAX_CONCURRENT_SEARCH_READS {
                    inspect_rollout_batch(&mut batch, query, detail, matches).await?;
                }
            }
        }
        Ok(())
    }
    .await;
    // Keep an earlier file error ahead of a later directory enumeration error.
    inspect_rollout_batch(&mut batch, query, detail, matches).await?;
    walked
}

async fn inspect_rollout_batch(
    batch: &mut Vec<PathBuf>,
    query: &RolloutSearchQuery,
    detail: SearchDetail,
    matches: &mut RolloutSearchMatches,
) -> io::Result<()> {
    let mut inspections = futures::stream::iter(batch.drain(..))
        .map(|path| async move {
            let (matched, snippet) = inspect_rollout_match(&path, query, detail, /* allow_missing */ true).await?;
            Ok::<_, io::Error>((path, matched, snippet))
        })
        .buffered(MAX_CONCURRENT_SEARCH_READS);
    while let Some(result) = inspections.next().await {
        let (path, matched, snippet) = result?;
        if matched {
            insert_rollout_match(matches, compression::plain_rollout_path(&path), snippet);
        }
    }
    Ok(())
}

async fn inspect_rollout_match(
    path: &Path,
    query: &RolloutSearchQuery,
    detail: SearchDetail,
    allow_missing: bool,
) -> io::Result<(bool, Option<String>)> {
    let mut lines = match compression::open_rollout_line_reader(path).await {
        Ok(lines) => lines,
        // The resolver already retried representation transitions. A stale
        // collection candidate is not a failure to read a surviving rollout.
        Err(error) if allow_missing && error.kind() == io::ErrorKind::NotFound => {
            return Ok((false, None));
        }
        Err(error) => return Err(error),
    };
    let mut matched = false;
    while let Some(line) = lines.next_line().await? {
        let line = line.as_str();
        let raw_match = query.json_matcher.is_match(line);
        if raw_match
            || line.contains(r"\u")
            || line.contains(r"\/")
            || has_multiple_preview_fields(line)
        {
            if let Some(snippet) = content_match_preview(line, &query.text_matcher, detail) {
                return Ok((true, Some(snippet)));
            }
            // Preserve matches outside message previews, e.g. tool output,
            // but a conservative candidate alone does not establish a match.
            matched |= raw_match;
        }
    }
    Ok((matched, None))
}

pub async fn first_rollout_content_match_snippet(
    path: &Path,
    search_term: &str,
) -> io::Result<Option<String>> {
    RolloutSearchQuery::new(search_term)?
        .first_content_match_snippet(path)
        .await
}

fn json_escaped_search_term(search_term: &str) -> io::Result<String> {
    let mut serialized = serde_json::to_string(search_term).map_err(io::Error::other)?;
    serialized.pop();
    serialized.remove(0);
    Ok(serialized)
}

fn case_insensitive_literal_regex(search_term: impl AsRef<str>) -> io::Result<Regex> {
    RegexBuilder::new(regex::escape(search_term.as_ref()).as_str())
        .case_insensitive(true)
        .build()
        .map_err(io::Error::other)
}

fn has_multiple_preview_fields(line: &str) -> bool {
    const TEXT: &str = r#""text""#;
    const REFUSAL: &str = r#""refusal""#;
    let mut fields = line.match_indices(TEXT);
    if fields.next().is_some() {
        fields.next().is_some() || line.contains(REFUSAL)
    } else {
        line.match_indices(REFUSAL).nth(1).is_some()
    }
}

fn content_match_preview(
    jsonl_line: &str,
    search_term: &Regex,
    detail: SearchDetail,
) -> Option<String> {
    let rollout_line = serde_json::from_str::<RolloutLine>(jsonl_line.trim()).ok()?;
    let preview = |text: &str| excerpt_around_match(text, search_term, detail);
    match &rollout_line.item {
        RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) => match &event.item {
            TurnItem::UserMessage(user) => {
                let mut segments = user.content.iter().filter_map(|input| match input {
                    UserInput::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                });
                let first = segments.next()?;
                if segments.next().is_none() {
                    preview(strip_user_message_prefix(first))
                } else {
                    preview(strip_user_message_prefix(&user.message()))
                }
            }
            TurnItem::AgentMessage(agent) => {
                let mut segments = agent.content.iter().map(|content| match content {
                    AgentMessageContent::Text { text } => text.as_str(),
                });
                let first = segments.next()?;
                let Some(second) = segments.next() else {
                    return preview(first.trim());
                };
                let text = std::iter::once(first)
                    .chain(std::iter::once(second))
                    .chain(segments)
                    .collect::<String>();
                preview(text.trim())
            }
            _ => None,
        },
        RolloutItem::ResponseItem(ResponseItem::Message { role, content, .. }) => {
            if role != "user" && role != "assistant" {
                return None;
            }
            let mut segments = content.iter().filter_map(content_item_text);
            let first = segments.next()?;
            let Some(second) = segments.next() else {
                return preview(first);
            };
            let text = std::iter::once(first)
                .chain(std::iter::once(second))
                .chain(segments)
                .collect::<Vec<_>>()
                .join(" ");
            preview(&text)
        }
        RolloutItem::SessionMeta(_)
        | RolloutItem::ToolManifest(_)
        | RolloutItem::ContextReplay { .. }
        | RolloutItem::SamplingBoundary(_)
        | RolloutItem::ReasoningGeneration(_)
        | RolloutItem::SessionDiagnostics(_)
        | RolloutItem::TurnContext(_)
        | RolloutItem::EventMsg(_)
        | RolloutItem::ResponseItem(_)
        | RolloutItem::InterAgentCommunicationMetadata { .. }
        | RolloutItem::Compacted(_)
        | RolloutItem::WorldState(_)
        | RolloutItem::AdditionalContextState { .. } => None,
    }
}

fn content_item_text(item: &ContentItem) -> Option<&str> {
    match item {
        ContentItem::InputText { text }
        | ContentItem::OutputText { text }
        | ContentItem::Refusal { refusal: text } => Some(text.as_str()),
        ContentItem::InputImage { .. } => None,
    }
}

fn excerpt_around_match(text: &str, search_term: &Regex, detail: SearchDetail) -> Option<String> {
    let matched = search_term.find(text)?;
    let match_start = matched.start();
    let match_end = matched.end();
    let excerpt_start = char_start_before(text, match_start, MATCH_CONTEXT_BEFORE_CHARS);
    let excerpt_end = char_end_after(text, match_end, MATCH_CONTEXT_AFTER_CHARS);
    let excerpt = &text[excerpt_start..excerpt_end];
    if matches!(detail, SearchDetail::PathsOnly) {
        // An empty String marks a renderable preview without allocating it.
        // Keep the same hydration and read-stop decisions: paths-only callers
        // still see errors after raw-only matches that would not end a read.
        return (!excerpt.trim().is_empty()).then(String::new);
    }
    let excerpt = normalize_preview_text(excerpt);
    if excerpt.is_empty() {
        return None;
    }

    let mut snippet = String::new();
    if excerpt_start > 0 {
        snippet.push_str("... ");
    }
    snippet.push_str(&excerpt);
    if excerpt_end < text.len() {
        snippet.push_str(" ...");
    }
    Some(snippet)
}

fn normalize_preview_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn char_start_before(text: &str, byte_index: usize, chars_before: usize) -> usize {
    text[..byte_index]
        .char_indices()
        .rev()
        .take(chars_before)
        .last()
        .map_or(byte_index, |(idx, _)| idx)
}

fn char_end_after(text: &str, byte_index: usize, chars_after: usize) -> usize {
    text[byte_index..]
        .char_indices()
        .nth(chars_after)
        .map(|(offset, _)| byte_index.saturating_add(offset))
        .unwrap_or(text.len())
}

