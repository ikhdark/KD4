//! Revision-checked streaming scan. Keep only a chunk, literal overlap,
//! recent line starts and the boundaries needed for this page.
use std::collections::BTreeMap;

use aho_corasick::AhoCorasick;
use codex_file_system::{ExecutorFileSystem, FILE_RANGE_MAX_BYTES, FileRangeChanged, FileRevision};
use codex_tools::CanonicalByteRange;
use codex_utils_path_uri::PathUri;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::FileSelector;
use crate::selector::search::{MatchContext, search_argument_error};
use crate::{
    ARTIFACT_SEARCH_MAX_CONTEXT_LINES, ARTIFACT_SEARCH_MAX_QUERY_BYTES,
    ARTIFACT_SEARCH_MAX_RESULTS, ToolOutputSelector as Selector,
};

pub(super) struct Reader<'a> {
    fs: &'a dyn ExecutorFileSystem,
    pub path: &'a PathUri,
    pub cancellation_token: &'a CancellationToken,
    /// A revision the caller named: any other one refuses the batch.
    required: Option<&'a str>,
    /// The revision of the last chunk read.
    pub revision: Option<String>,
    /// Set by the first chunk. Later chunks end here however long the file becomes.
    pub size: Option<u64>,
    /// The file length at `revision`.
    length: u64,
    /// The revision moved on between two chunks. `settle` decides what that means.
    moved: bool,
    /// Every chunk read without a named revision, to read again in `settle`.
    seen: Vec<(u64, usize, [u8; 32])>,
    /// Waits for the writer so far.
    pub waits: usize,
    /// Why a read failed, if the source changed. Otherwise it is unreadable.
    pub change: Option<Change>,
}

/// How the source changed, when that made a read fail.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Change {
    /// Its writer left no moment to read one chunk, or a named revision is gone.
    Busy,
    /// It was replaced, shortened or rewritten, not only appended to.
    Rewritten,
}

const REVISION_CHANGED: &str =
    "file revision changed or range incomplete during byte-range batch; no mixed-revision bytes delivered";

const PREFIX_CHANGED: &str =
    "file was rewritten, not only appended to, during byte-range batch; no mixed-revision bytes delivered";

impl<'a> Reader<'a> {
    pub fn new(
        fs: &'a dyn ExecutorFileSystem, path: &'a PathUri, cancellation_token: &'a CancellationToken,
        required: Option<&'a str>,
    ) -> Self {
        Self {
            fs, path, cancellation_token, required, revision: None, size: None, length: 0,
            moved: false, seen: Vec::new(), waits: 0, change: None,
        }
    }

    pub async fn read(&mut self, start: u64, len: usize) -> Result<Vec<u8>, String> {
        let bytes = self.fetch(start, len).await?;
        if self.required.is_none() {
            self.seen.push((start, len, Sha256::digest(&bytes).into()));
        }
        Ok(bytes)
    }

    /// Metadata can only show that the same file is not shorter than before. What it
    /// held until then is unproven until `settle`.
    async fn fetch(&mut self, start: u64, len: usize) -> Result<Vec<u8>, String> {
        let read = loop {
            let read = tokio::select! {
                biased;
                _ = self.cancellation_token.cancelled() => return Err(super::READ_FILE_CANCELLED.into()),
                read = self.fs.read_file_range(self.path, start, len, self.required) => read,
            };
            let err = match read {
                Ok(read) => break read,
                Err(err) => err,
            };
            let changed = FileRangeChanged::is_cause_of(&err);
            if changed && self.required.is_none() && self.waits + 1 < super::SOURCE_READ_ATTEMPTS {
                self.waits += 1;
                if super::source_settled(self.cancellation_token).await { continue; }
                return Err(super::READ_FILE_CANCELLED.into());
            }
            // The first chunk had this position inside the file, so the file is shorter now.
            let shortened = err.kind() == std::io::ErrorKind::InvalidInput
                && self.size.is_some_and(|size| start < size);
            self.change = if shortened { Some(Change::Rewritten) } else { changed.then_some(Change::Busy) };
            return Err(format!("unable to read byte range: {err}"));
        };
        let size = self.size.unwrap_or(read.file_bytes);
        if let Some(before) = self.revision.as_deref().or(self.required)
            && *before != read.revision
        {
            if self.required.is_some() || read.file_bytes < self.length
                || !FileRevision::same_file(before, &read.revision)
            {
                return Err(self.rewritten(REVISION_CHANGED));
            }
            self.moved = true;
        }
        let wanted = start.saturating_add(len as u64).min(size).saturating_sub(start) as usize;
        let mut bytes = read.bytes;
        if bytes.len() < wanted {
            return Err(self.rewritten(REVISION_CHANGED));
        }
        bytes.truncate(wanted);
        self.size = Some(size);
        self.length = read.file_bytes;
        self.revision = Some(read.revision);
        Ok(bytes)
    }

    /// Call after the last chunk and before delivering any. If the file changed on the
    /// way, accept it only if it grew and every chunk still reads the same: then all
    /// chunks held together when the last one was first read.
    pub async fn settle(&mut self) -> Result<(), String> {
        if !self.moved {
            return Ok(());
        }
        for (start, len, digest) in std::mem::take(&mut self.seen) {
            if <[u8; 32]>::from(Sha256::digest(self.fetch(start, len).await?)) != digest {
                return Err(self.rewritten(PREFIX_CHANGED));
            }
        }
        if self.grown_to().is_none() {
            return Err(self.rewritten(REVISION_CHANGED));
        }
        Ok(())
    }

    /// After a pass that did not go through `read`: whether the file still begins with what it read.
    pub async fn settle_prefix(&mut self, size: u64, prefix: (u64, [u8; 32])) -> Result<(), String> {
        let last = size.min(1);
        self.read(size - last, last as usize).await?;
        if !self.moved {
            return Ok(());
        }
        let path = self.path.to_abs_path().map_err(|error| error.to_string())?;
        let again = tokio::task::spawn_blocking(move || {
            let mut source = Hashed::new(std::io::Read::take(std::fs::File::open(path.as_path())?, prefix.0));
            std::io::copy(&mut source, &mut std::io::sink())?;
            std::io::Result::Ok(source.finish())
        }).await.map_err(|error| error.to_string())?.map_err(|error| format!("unable to read rows: {error}"))?;
        if again == prefix { Ok(()) } else { Err(self.rewritten(PREFIX_CHANGED)) }
    }

    fn rewritten(&mut self, message: &str) -> String {
        self.change = Some(Change::Rewritten);
        message.into()
    }

    /// The file length at `revision`, if it is past the size that the chunks end at.
    pub fn grown_to(&self) -> Option<u64> {
        (self.length > self.size?).then_some(self.length)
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

/// A source with the length and the digest of what was read from it.
pub(super) struct Hashed<R> {
    source: R,
    bytes: u64,
    digest: Sha256,
}

impl<R: std::io::Read> Hashed<R> {
    pub fn new(source: R) -> Self {
        Self { source, bytes: 0, digest: Sha256::new() }
    }

    pub fn finish(self) -> (u64, [u8; 32]) {
        (self.bytes, self.digest.finalize().into())
    }
}

impl<R: std::io::Read> std::io::Read for Hashed<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.source.read(buffer)?;
        self.digest.update(&buffer[..count]);
        self.bytes += count as u64;
        Ok(count)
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
