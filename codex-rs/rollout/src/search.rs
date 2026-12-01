use std::collections::HashMap;
use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::path::PathBuf;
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

const MAX_CONCURRENT_SEARCH_READS: usize = 4;
const MATCH_CONTEXT_BEFORE_CHARS: usize = 48;
const MATCH_CONTEXT_AFTER_CHARS: usize = 96;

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
    // Nearly every rollout starts with a payload reference (session metadata
    // carries the base instructions), and ripgrep cannot see the body behind
    // it. Search the retained bodies first so only references to matching
    // bodies become hydration candidates, rather than every rollout.
    let started = observation.is_some().then(Instant::now);
    let payload_patterns = matching_payload_patterns(
        rg_command,
        &home.join(super::payload_artifact::PAYLOAD_DIRECTORY),
        &query.json_search_term,
    )
    .await;
    if let (Some(observation), Some(started)) = (observation.as_mut(), started) {
        observation.payload_search_us = started.elapsed().as_micros() as u64;
    }
    let Some(payload_patterns) = payload_patterns? else {
        return scan_fallback_matches(root.as_path(), query, detail, observation).await;
    };
    let started = observation.is_some().then(Instant::now);
    let plain_matches = ripgrep_rollout_paths(
        rg_command,
        root.as_path(),
        &query.json_search_term,
        &payload_patterns,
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

/// Above this many matching bodies, every payload reference stays a candidate
/// instead of one literal per digest, bounding the ripgrep command line.
const MAX_PAYLOAD_DIGEST_PATTERNS: usize = 128;

/// Literal patterns naming rollout lines whose retained payload body contains
/// the search term: the digests of matching bodies, or the payload kind itself
/// when there are too many to name or the body search cannot complete. `None`
/// when ripgrep cannot run, so the caller keeps its directory-scan fallback.
async fn matching_payload_patterns(
    rg_command: &Path,
    payload_root: &Path,
    json_search_term: &str,
) -> io::Result<Option<Vec<String>>> {
    if !tokio::fs::try_exists(payload_root).await? {
        return Ok(Some(Vec::new()));
    }
    let mut command = Command::new(rg_command);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    command
        .arg("--files-with-matches")
        .arg("--fixed-strings")
        .arg("--ignore-case")
        .arg("--no-ignore")
        .arg("--glob")
        .arg("*.json")
        .arg("-e")
        .arg(json_search_term)
        .arg("--")
        .arg(payload_root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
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
        .ok_or_else(|| io::Error::other("ripgrep payload search stdout was not captured"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("ripgrep payload search stderr was not captured"))?;
    let collect_and_reap = async {
        let mut stdout = BufReader::new(stdout);
        let mut digests = HashSet::new();
        let mut line = Vec::new();
        while stdout.read_until(b'\n', &mut line).await? != 0 {
            if let Some(digest) = payload_digest_from_path(&line) {
                digests.insert(digest);
                if digests.len() > MAX_PAYLOAD_DIGEST_PATTERNS {
                    // The conservative fallback is already fixed; kill the scan
                    // and reap it rather than drain potentially unbounded output.
                    if let Err(error) = child.start_kill()
                        && child.try_wait()?.is_none()
                    {
                        return Err(error);
                    }
                    child.wait().await?;
                    return Ok((digests, None));
                }
            }
            line.clear();
        }
        Ok::<_, io::Error>((digests, Some(child.wait().await?)))
    };
    let ((digests, status), stderr_is_empty) =
        tokio::try_join!(collect_and_reap, drain_and_check_empty(stderr))?;
    let all_references = vec![super::payload_artifact::KIND.to_string()];
    let Some(status) = status else {
        return Ok(Some(all_references));
    };
    if !status.success() && !(status.code() == Some(1) && stderr_is_empty) {
        // An unreadable body must not hide a match: keep every reference.
        tracing::warn!(
            root = %payload_root.display(),
            "rollout payload search failed; inspecting every payload reference"
        );
        return Ok(Some(all_references));
    }
    let mut digests = digests.into_iter().collect::<Vec<_>>();
    digests.sort_unstable();
    Ok(Some(digests))
}

/// Digest named by one `--files-with-matches` output line.
fn payload_digest_from_path(line: &[u8]) -> Option<String> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let name = line.rsplit(|byte| *byte == b'/' || *byte == b'\\').next()?;
    let digest = name.strip_suffix(b".json")?;
    (digest.len() == 64 && digest.iter().all(u8::is_ascii_hexdigit))
        .then(|| String::from_utf8_lossy(digest).to_ascii_lowercase())
}

async fn ripgrep_rollout_paths(
    rg_command: &Path,
    root: &Path,
    json_search_term: &str,
    payload_patterns: &[String],
    search_term: &Regex,
    detail: SearchDetail,
) -> io::Result<Option<RolloutSearchMatches>> {
    // The collection may have disappeared during the payload search.
    if !tokio::fs::try_exists(root).await? {
        return Ok(Some(HashMap::new()));
    }

    let mut command =
        rollout_ripgrep_command(rg_command, root, json_search_term, payload_patterns);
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

    if !status.success() {
        if status.code() == Some(1) && stderr_is_empty {
            return Ok(Some(HashMap::new()));
        }

        return Err(io::Error::other(format!(
            "ripgrep rollout search failed under {}",
            root.display()
        )));
    }

    Ok(Some(matches))
}

fn rollout_ripgrep_command(
    rg_command: &Path,
    root: &Path,
    json_search_term: &str,
    payload_patterns: &[String],
) -> Command {
    let mut command = Command::new(rg_command);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    command
        .arg("--json")
        .arg("--max-count=1")
        .arg("--fixed-strings")
        .arg("--ignore-case")
        .arg("--no-ignore")
        .arg("--glob")
        .arg("*.jsonl")
        .arg("-e")
        .arg(json_search_term);
    // A reference to a matching body is a candidate; other references are not.
    for pattern in payload_patterns {
        command.arg("-e").arg(pattern);
    }
    command
        .arg("--")
        .arg(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

async fn read_ripgrep_rollout_matches(
    stdout: impl AsyncRead + Unpin,
    root: &Path,
    search_term: &Regex,
    detail: SearchDetail,
) -> io::Result<RolloutSearchMatches> {
    let mut lines = BufReader::new(stdout).lines();
    let mut matches = HashMap::new();
    while let Some(line) = lines.next_line().await? {
        let Some((path, snippet)) =
            parse_ripgrep_rollout_match(&line, root, search_term, detail).await
        else {
            continue;
        };
        insert_rollout_match(&mut matches, path, snippet);
    }
    Ok(matches)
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

#[derive(Deserialize)]
struct RipgrepEvent {
    #[serde(rename = "type")]
    kind: String,
    data: RipgrepMatchData,
}

// Deserialize only the fields search consumes. In particular, skip submatches
// without allocating a JSON tree for their per-match details.
#[derive(Deserialize)]
struct RipgrepMatchData {
    path: Value,
    #[serde(default)]
    lines: Value,
}

async fn parse_ripgrep_rollout_match(
    line: &str,
    root: &Path,
    search_term: &Regex,
    detail: SearchDetail,
) -> Option<(PathBuf, Option<String>)> {
    let RipgrepEvent { kind, data } = serde_json::from_str(line).ok()?;
    if kind != "match" {
        return None;
    }
    let path_text = data.path.get("text")?.as_str()?;
    let path = PathBuf::from(path_text);
    let path = if path.is_absolute() {
        path
    } else {
        root.join(path)
    };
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
        if !query.json_matcher.is_match(line.as_str()) {
            continue;
        }
        matched = true;
        if let Some(snippet) = content_match_preview(line.as_str(), &query.text_matcher, detail) {
            return Ok((true, Some(snippet)));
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

fn content_match_preview(
    jsonl_line: &str,
    search_term: &Regex,
    detail: SearchDetail,
) -> Option<String> {
    let rollout_line = serde_json::from_str::<RolloutLine>(jsonl_line.trim()).ok()?;
    let preview = |text: &str| excerpt_around_match(text, search_term, detail);
    match &rollout_line.item {
        RolloutItem::EventMsg(EventMsg::UserMessage(user)) => {
            preview(strip_user_message_prefix(&user.message))
        }
        RolloutItem::EventMsg(EventMsg::AgentMessage(agent)) => preview(agent.message.trim()),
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
        | RolloutItem::TurnContext(_)
        | RolloutItem::EventMsg(_)
        | RolloutItem::ResponseItem(_)
        | RolloutItem::InterAgentCommunication(_)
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

