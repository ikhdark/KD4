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
use super::earlier_pages::{self, Chunk};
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
    required_at_start: Option<&'a str>,
    /// Another reader took bytes, which shows nothing about the revision.
    streamed: bool,
    /// The revision of the last chunk read.
    pub revision: Option<String>,
    /// Set by the first chunk. Later chunks end here however long the file becomes.
    pub size: Option<u64>,
    /// The file length at `revision`.
    length: u64,
    /// The revision moved on between two chunks. `settle` decides what that means.
    moved: bool,
    /// Every chunk read, to read again in `settle`.
    seen: Vec<Chunk>,
    /// The file has grown since the named revision. The read keeps to what that revision held.
    pub continued: bool,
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
            fs, path, cancellation_token, required, required_at_start: required, streamed: false, revision: None, size: None, length: 0,
            moved: false, seen: Vec::new(), continued: false, waits: 0, change: None,
        }
    }

    pub async fn read(&mut self, start: u64, len: usize) -> Result<Vec<u8>, String> {
        let bytes = self.fetch(start, len).await?;
        self.seen.push((start, len, Sha256::digest(&bytes).into()));
        Ok(bytes)
    }

    /// Bytes that another reader took from the start of the file.
    pub fn record_stream(&mut self, len: usize, digest: [u8; 32]) {
        self.seen.push((0, len, digest));
        self.streamed = true;
    }

    /// Goes on after the pages of the named revision, if this process still knows what they held.
    fn continue_named(&mut self) -> bool {
        let Some(named) = self.required else { return false };
        let Some(pages) = earlier_pages::recall(&self.path.to_string(), named) else { return false };
        self.required = None;
        self.revision = Some(named.to_owned());
        self.size = Some(pages.length);
        self.length = pages.length;
        self.seen.extend(pages.chunks);
        (self.moved, self.continued) = (true, true);
        true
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
            if changed && self.continue_named() { continue; }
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
        if self.streamed {
            self.fetch(0, 1).await?;
        }
        let named = self.continued.then(|| self.required_at_start.unwrap_or_default());
        if self.moved {
            let seen = std::mem::take(&mut self.seen);
            for &(start, len, digest) in &seen {
                let (mut held, mut pos) = (Sha256::new(), start);
                let end = start + len as u64;
                loop {
                    let next = (end - pos).min(FILE_RANGE_MAX_BYTES as u64) as usize;
                    held.update(self.fetch(pos, next).await?);
                    pos += next as u64;
                    if pos >= end { break; }
                }
                if <[u8; 32]>::from(held.finalize()) != digest {
                    return Err(self.rewritten(PREFIX_CHANGED));
                }
            }
            if self.size.is_none_or(|size| self.length <= size) {
                return Err(self.rewritten(REVISION_CHANGED));
            }
            self.seen = seen;
        }
        // These bytes are those of the named revision, so a further page can name it again.
        if let Some(named) = named {
            self.revision = Some(named.to_owned());
        } else if let Some(revision) = &self.revision {
            earlier_pages::remember(&self.path.to_string(), revision, self.length, &self.seen);
        }
        Ok(())
    }

    fn rewritten(&mut self, message: &str) -> String {
        self.change = Some(Change::Rewritten);
        message.into()
    }

    /// The file length at `revision`, if it is past the size that the chunks end at.
    pub fn grown_to(&self) -> Option<u64> {
        (!self.continued && self.length > self.size?).then_some(self.length)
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

/// The start and end of the first match from an offset of the window on.
enum Matcher {
    Literal(AhoCorasick),
    Regex(regex::bytes::Regex),
}

/// A regex match may be this long, and may look this far for a boundary, across two chunks.
const REGEX_OVERLAP: usize = 64 * 1024;

impl Matcher {
    fn new(selector: &Selector) -> Result<Self, String> {
        let Selector::Search { query, regex, case_insensitive, .. } = selector else { unreachable!() };
        if *regex {
            crate::selector::search::compile_regex(query, *case_insensitive).map(Self::Regex)
        } else {
            AhoCorasick::builder().ascii_case_insensitive(*case_insensitive)
                .build([query.as_bytes()]).map(Self::Literal).map_err(|err| err.to_string())
        }
    }

    fn find_at(&self, window: &[u8], from: usize) -> Option<(usize, usize)> {
        match self {
            Self::Literal(literal) => literal.find(&window[from..]).map(|hit| (from + hit.start(), from + hit.end())),
            // Anchors and word boundaries see the bytes before the offset.
            Self::Regex(regex) => regex.find_at(window, from).map(|hit| (hit.start(), hit.end())),
        }
    }

    /// Bytes at the end of a window in which a match may still be cut off.
    fn overlap(&self) -> usize {
        match self {
            Self::Literal(_) => ARTIFACT_SEARCH_MAX_QUERY_BYTES - 1,
            Self::Regex(_) => REGEX_OVERLAP,
        }
    }
}

pub(super) struct Hits {
    matcher: Matcher,
    /// A match without a byte, which has no position to go on from.
    pub zero_width: bool,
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
        let Selector::Search { start_byte, max_results, context_lines, regex, .. } = selector
            else { unreachable!() };
        if let Some(message) = search_argument_error(selector, size) {
            return Err(message);
        }
        Ok(Self {
            matcher: Matcher::new(selector)?, zero_width: false, cursor: *start_byte as usize, limit: (*max_results).min(ARTIFACT_SEARCH_MAX_RESULTS),
            context: (*context_lines).min(ARTIFACT_SEARCH_MAX_CONTEXT_LINES),
            exact: !*regex, total: 0, offsets: Vec::new(), contexts: Vec::new(),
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

pub(super) fn scan_too_large() -> String {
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
                FileSelector::Exact(s @ Selector::Search { enclosing: false, .. }) => {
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
        let overlap = index.searches.values().flatten().map(|hits| hits.matcher.overlap()).max().unwrap_or(0);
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
                if !hits.count_complete() || hits.cursor >= end || hits.zero_width { continue; }
                // What starts later is found in the next window, which has all of it.
                let settled = if end == size as usize || matches!(hits.matcher, Matcher::Literal(_)) {
                    end
                } else {
                    end.saturating_sub(REGEX_OVERLAP)
                };
                hits.cursor = hits.cursor.max(base);
                while let Some((start, stop)) = hits.matcher.find_at(&window, hits.cursor - base) {
                    let (start, stop) = (base + start, base + stop);
                    if start >= settled && settled < end { break; }
                    if start == stop {
                        hits.zero_width = true;
                        break;
                    }
                    hits.cursor = stop;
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
            let drop_lines = starts.len().saturating_sub(overlap + ARTIFACT_SEARCH_MAX_CONTEXT_LINES + 2);
            starts.drain(..drop_lines);
            first_line += drop_lines;
            let discard = window.len().saturating_sub(overlap);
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
