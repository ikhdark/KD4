//! Searches a collection's rollouts for a term: candidates, hydration, compressed scan, fallback.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use futures::StreamExt;
use regex::Regex;
use regex::RegexBuilder;

use super::ARCHIVED_SESSIONS_SUBDIR;
use super::SESSIONS_SUBDIR;
use super::compression;

mod match_preview;
mod ripgrep;

use ripgrep::ripgrep_rollout_paths;
use ripgrep::selected_payload_candidates;
use match_preview::content_match_preview;

const MAX_CONCURRENT_SEARCH_READS: usize = 4;

/// Search matches keyed by the canonical `.jsonl` path for each rollout.
pub type RolloutSearchMatches = HashMap<PathBuf, Option<String>>;

/// Compiled literal matchers shared by candidate search and snippet extraction.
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
        let mut observation =
            tracing::enabled!(target: "codex_storage_search_phases", tracing::Level::TRACE)
                .then(ContentSearchObservation::new);
        let result = search_rollout_matches_with_query(
            rg_command,
            codex_home,
            archived,
            self,
            &mut observation,
        )
        .await;
        if let Some(observation) = observation {
            observation.emit(&result);
        }
        result
    }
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
    )
    .await;
    if let (Some(observation), Some(started)) = (observation.as_mut(), started) {
        observation.plain_search_us = started.elapsed().as_micros() as u64;
    }
    let Some(mut matches) = plain_matches? else {
        return scan_fallback_matches(root.as_path(), query, observation).await;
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
        return scan_fallback_matches(root.as_path(), query, observation).await;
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
            let inspected = inspect_rollout_match(&path, query).await;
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
    observation: &mut Option<ContentSearchObservation>,
) -> io::Result<RolloutSearchMatches> {
    let started = observation.is_some().then(Instant::now);
    let mut matches = HashMap::new();
    let result =
        scan_rollout_matches(root, query, /*compressed_only*/ false, &mut matches).await;
    if let (Some(observation), Some(started)) = (observation.as_mut(), started) {
        observation.fallback_used = true;
        observation.fallback_scan_us = started.elapsed().as_micros() as u64;
    }
    result.map(|()| matches)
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
                    inspect_rollout_batch(&mut batch, query, matches).await?;
                }
            }
        }
        Ok(())
    }
    .await;
    // Keep an earlier file error ahead of a later directory enumeration error.
    inspect_rollout_batch(&mut batch, query, matches).await?;
    walked
}

async fn inspect_rollout_batch(
    batch: &mut Vec<PathBuf>,
    query: &RolloutSearchQuery,
    matches: &mut RolloutSearchMatches,
) -> io::Result<()> {
    let mut inspections = futures::stream::iter(batch.drain(..))
        .map(|path| async move {
            let (matched, snippet) = inspect_rollout_match(&path, query).await?;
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
) -> io::Result<(bool, Option<String>)> {
    let mut lines = match compression::open_rollout_line_reader(path).await {
        Ok(lines) => lines,
        // The resolver already retried representation transitions. A stale
        // collection candidate is not a failure to read a surviving rollout.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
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
            if let Some(snippet) = content_match_preview(line, &query.text_matcher) {
                return Ok((true, Some(snippet)));
            }
            // Preserve matches outside message previews, e.g. tool output,
            // but a conservative candidate alone does not establish a match.
            matched |= raw_match;
        }
    }
    Ok((matched, None))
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
