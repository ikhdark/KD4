//! Owns reading a complete ripgrep JSON result stream.

use std::io;
use std::process::ExitStatus;

use serde::Deserialize;
use serde_json::Value;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncRead;
use tokio::io::BufReader;

pub(super) struct RipgrepSearch<T> {
    results: T,
    had_matches: bool,
}

impl<T> RipgrepSearch<T> {
    pub(super) fn confirmed(self, status: ExitStatus, stderr_is_empty: bool) -> Option<T> {
        let expected_code = if self.had_matches { 0 } else { 1 };
        (stderr_is_empty && status.code() == Some(expected_code)).then_some(self.results)
    }
}

pub(super) struct RipgrepMatchStream<R> {
    reader: BufReader<R>,
    line: String,
    coverage: Option<RipgrepJsonCoverage>,
}

impl<R: AsyncRead + Unpin> RipgrepMatchStream<R> {
    pub(super) fn new(stdout: R) -> Self {
        Self {
            reader: BufReader::new(stdout),
            line: String::new(),
            coverage: Some(RipgrepJsonCoverage::default()),
        }
    }

    pub(super) async fn next_match(&mut self) -> io::Result<Option<RipgrepMatchData>> {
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

    pub(super) fn reject(&mut self) {
        self.coverage = None;
    }

    pub(super) async fn finish<T>(mut self, results: T) -> io::Result<Option<RipgrepSearch<T>>> {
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

    pub(super) fn finish<T>(self, results: T) -> Option<RipgrepSearch<T>> {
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
pub(super) struct RipgrepMatchData {
    pub(super) path: Value,
    pub(super) lines: Value,
}
