//! Revision-checked streaming scan. Keep only a chunk, literal overlap,
//! recent line starts and the boundaries needed for this page.
use std::collections::BTreeMap;

use aho_corasick::AhoCorasick;
use codex_file_system::{ExecutorFileSystem, FILE_RANGE_MAX_BYTES, FileRangeChanged};
use codex_tools::CanonicalByteRange;
use codex_utils_path_uri::PathUri;
use tokio_util::sync::CancellationToken;

use super::FileSelector;
use crate::selector::search::{MatchContext, search_argument_error};
use crate::{
    ARTIFACT_SEARCH_MAX_CONTEXT_LINES, ARTIFACT_SEARCH_MAX_QUERY_BYTES,
    ARTIFACT_SEARCH_MAX_RESULTS, ToolOutputSelector as Selector,
};

pub(super) struct Reader<'a> {
    pub fs: &'a dyn ExecutorFileSystem,
    pub path: &'a PathUri,
    pub cancellation_token: &'a CancellationToken,
    pub revision: Option<String>,
    pub size: Option<u64>,
    /// A read failed because the source changed, not because it is unreadable.
    pub changed: bool,
}

const REVISION_CHANGED: &str =
    "file revision changed or range incomplete during byte-range batch; no mixed-revision bytes delivered";

impl Reader<'_> {
    pub async fn read(&mut self, start: u64, len: usize) -> Result<Vec<u8>, String> {
        let read = tokio::select! {
            biased;
            _ = self.cancellation_token.cancelled() => return Err(super::READ_FILE_CANCELLED.into()),
            read = self.fs.read_file_range(self.path, start, len, self.revision.as_deref()) =>
                read.map_err(|err| {
                    self.changed = FileRangeChanged::is_cause_of(&err);
                    format!("unable to read byte range: {err}")
                })?,
        };
        let end = start.saturating_add(len as u64);
        if self.size.is_some_and(|size| size != read.file_bytes)
            || self.revision.as_ref().is_some_and(|expected| expected != &read.revision)
            || read.bytes.len() as u64 != end.min(read.file_bytes).saturating_sub(start)
        {
            self.changed = true;
            return Err(REVISION_CHANGED.into());
        }
        self.size = Some(read.file_bytes);
        self.revision = Some(read.revision);
        Ok(read.bytes)
    }

    pub async fn body(&mut self, range: CanonicalByteRange) -> Result<Vec<u8>, String> {
        let mut bytes = Vec::with_capacity(range.len() as usize);
        let mut pos = range.start;
        while pos < range.end {
            let len = (range.end - pos).min(FILE_RANGE_MAX_BYTES as u64) as usize;
            bytes.extend(self.read(pos, len).await?);
            pos += len as u64;
        }
        Ok(bytes)
    }
}

pub(super) struct Hits {
    matcher: AhoCorasick,
    cursor: usize,
    limit: usize,
    context: usize,
    exact: bool,
    pub total: usize,
    pub offsets: Vec<(usize, usize)>,
    pub contexts: Vec<MatchContext>,
}

impl Hits {
    fn new(selector: &Selector, size: u64) -> Result<Self, String> {
        let Selector::Search { query, case_insensitive, start_byte, max_results, context_lines,
            exact_match_count, .. } = selector else { unreachable!() };
        if let Some(message) = search_argument_error(selector, size) {
            return Err(message);
        }
        let matcher = AhoCorasick::builder().ascii_case_insensitive(*case_insensitive)
            .build([query.as_bytes()]).map_err(|err| err.to_string())?;
        Ok(Self {
            matcher, cursor: *start_byte as usize, limit: (*max_results).min(ARTIFACT_SEARCH_MAX_RESULTS),
            context: (*context_lines).min(ARTIFACT_SEARCH_MAX_CONTEXT_LINES),
            exact: *exact_match_count, total: 0, offsets: Vec::new(), contexts: Vec::new(),
        })
    }

    pub fn count_complete(&self) -> bool {
        self.exact || self.total <= self.limit
    }
}

#[derive(Default)]
pub(super) struct Index {
    pub searches: BTreeMap<usize, Result<Hits, String>>,
    pub lines: usize,
    boundaries: BTreeMap<usize, u64>,
    pub refusal: Option<String>,
}

const LIVE_TEXT_NEEDS_UTF8: &str =
    "Live line/search selection requires displayable UTF-8; use revision-guarded bytes with encoding:hex or base64.";

pub(super) const SCAN_BYTES: u64 = 512 * 1024 * 1024;

fn scan_too_large() -> String {
    format!("Live line/search scan exceeds {} MiB; use revision-guarded bytes.", SCAN_BYTES / (1024 * 1024))
}

impl Index {
    pub fn range(&self, start: usize, end: usize, size: u64) -> Option<CanonicalByteRange> {
        if start == 0 || start > end || start > self.lines {
            return None;
        }
        let end = if end >= self.lines { size } else { *self.boundaries.get(&(end + 1))? };
        Some(CanonicalByteRange::new(*self.boundaries.get(&start)?, end))
    }

    fn request(&mut self, start: usize, end: usize) {
        self.boundaries.insert(start, 0);
        self.boundaries.insert(end.saturating_add(1), 0);
    }

    pub async fn scan(reader: &mut Reader<'_>, selectors: &[FileSelector], size: u64,
        mut chunk: Vec<u8>, mut line_scan: Option<&mut super::LineScan>) -> Result<Self, String> {
        let mut index = Self::default();
        for (i, selector) in selectors.iter().enumerate() {
            match selector {
                FileSelector::Exact(Selector::Lines { start, end }) => index.request(*start, *end),
                FileSelector::Exact(s @ Selector::Search { regex: false, enclosing: false, .. }) => {
                    index.searches.insert(i, Hits::new(s, size));
                }
                _ => {}
            }
        }
        if index.boundaries.is_empty() {
            line_scan = None;
        }
        if index.searches.is_empty() && index.boundaries.is_empty() {
            return Ok(index);
        }
        if size > SCAN_BYTES {
            index.refusal = Some(scan_too_large());
            return Ok(index);
        }
        // One streaming pass serves the line windows and as many independent
        // searches as the aggregate budget allows. Retain invalid diagnostics;
        // the caller returns individual cursors for the unscanned suffix.
        let mut available = SCAN_BYTES / size.max(1);
        index.searches.retain(|_, hits| {
            if hits.is_err() { return true; }
            if available == 0 { return false; }
            available -= 1;
            true
        });
        let mut starts = vec![0usize];
        let mut first_line = 1;
        let mut base = 0;
        let mut pos = 0;
        let mut window = Vec::new();
        let mut utf8 = Vec::new();
        loop {
            let end = pos + chunk.len();
            if let Some(scan) = line_scan.as_deref_mut() {
                scan.update(pos as u64, &chunk);
            }
            utf8.extend_from_slice(&chunk);
            match super::super::encoding::display_page(&utf8, pos == 0, end < size as usize) {
                super::super::encoding::DisplayPage::Text(text) => {
                    let valid = text.len();
                    utf8.drain(..valid);
                }
                _ => {
                    index.refusal = Some(LIVE_TEXT_NEEDS_UTF8.into());
                    return Ok(index);
                }
            }
            starts.extend(memchr::memchr_iter(b'\n', &chunk).map(|n| pos + n + 1)
                .filter(|&offset| offset < size as usize));
            window.extend_from_slice(&chunk);
            let line = |offset| first_line - 1 + starts.partition_point(|&s| s <= offset);
            for hits in index.searches.values_mut().filter_map(|r| r.as_mut().ok()) {
                if !hits.count_complete() || hits.cursor >= end { continue; }
                let origin = hits.cursor.max(base);
                for hit in hits.matcher.find_iter(&window[origin - base..]) {
                    let start = origin + hit.start();
                    hits.cursor = origin + hit.end();
                    hits.total += 1;
                    if hits.total <= hits.limit {
                        let left = line(start);
                        let right = line(hits.cursor - 1);
                        let from = left.saturating_sub(hits.context).max(1);
                        let to = right + hits.context;
                        hits.offsets.push((start, hits.cursor));
                        hits.contexts.push((left, right, from, to, None));
                        index.boundaries.entry(from).or_default();
                        index.boundaries.entry(to + 1).or_default();
                    } else if !hits.exact {
                        break;
                    }
                }
            }
            index.lines = first_line + starts.len() - 1;
            for (&n, offset) in index.boundaries.range_mut(first_line..=index.lines) {
                *offset = starts[n - first_line] as u64;
            }
            if end == size as usize { break; }
            // Retain enough line history even for an all-newline needle.
            let drop_lines = starts.len().saturating_sub(
                ARTIFACT_SEARCH_MAX_QUERY_BYTES + ARTIFACT_SEARCH_MAX_CONTEXT_LINES + 1);
            starts.drain(..drop_lines);
            first_line += drop_lines;
            let discard = window.len().saturating_sub(ARTIFACT_SEARCH_MAX_QUERY_BYTES - 1);
            window.drain(..discard);
            base += discard;
            pos = end;
            chunk = reader.read(pos as u64, FILE_RANGE_MAX_BYTES).await?;
        }
        for hits in index.searches.values_mut().filter_map(|r| r.as_mut().ok()) {
            for context in &mut hits.contexts {
                context.3 = context.3.min(index.lines);
            }
        }
        Ok(index)
    }
}
