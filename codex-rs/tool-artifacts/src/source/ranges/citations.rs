//! Bind live line selections and text continuations to rechecked source and body hashes.
use std::collections::BTreeMap;

use codex_file_system::{ExecutorFileSystem, FILE_RANGE_MAX_BYTES, FileRevision};
use codex_utils_path_uri::PathUri;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::scan::{Index, Reader, SCAN_BYTES};
use super::{FileSelector, MAX_SERIALIZED_RANGE_BYTES, SOURCE_READ_ATTEMPTS, source_settled};
use crate::{ToolOutputSelector as Selector, ToolOutputSelectorResult as Row, ToolOutputSelectorStatus as Status};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LiveLineRead {
    pub uri: String,
    /// Names the file object that was read. The digests decide whether its content still applies.
    revision: String,
    bytes: u64,
    scan_sha256: Option<String>,
    windows: Vec<Window>,
}

// Older observations have only the three fields of a complete line window.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Window(u64, u64, String, #[serde(default)] Delivery);

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Delivery {
    #[default]
    Lines,
    Prefix { until: u64 },
    Bytes,
}

/// Ranges delivered from a recorded whole-file snapshot, with the length and hash of that file.
/// It names content only: a record has no file identity.
pub struct SnapshotRead<'a> {
    pub sha256: &'a str,
    pub bytes: u64,
    pub ranges: &'a [(u64, u64)],
}

/// Why earlier reads do not support cited lines of the current file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadGap {
    /// The file is another one now, or its bytes up to the end that was read are not the same.
    Changed,
    /// The file changed during every attempt to check it.
    Changing,
    Uncovered,
    Unreadable,
}

impl ReadGap {
    fn of_read(reader: &Reader<'_>) -> Self {
        if reader.change.is_some() { Self::Changing } else { Self::Unreadable }
    }
}

/// A revision is a weak metadata token. The scan binds the line index to
/// content; the later reads that populate each row must also match that content.
#[derive(Default)]
pub struct LineScan {
    source: Sha256,
    windows: BTreeMap<(u64, u64), Sha256>,
    /// Digests of the first N bytes, for reads of a file that had N bytes.
    prefixes: BTreeMap<u64, Option<String>>,
}

impl LineScan {
    pub(super) fn update(&mut self, offset: u64, chunk: &[u8]) {
        let end = offset + chunk.len() as u64;
        let mut hashed = 0;
        for (&bytes, digest) in self.prefixes.range_mut(offset + 1..end + 1) {
            let upto = (bytes - offset) as usize;
            self.source.update(&chunk[hashed..upto]);
            *digest = Some(hex::encode(self.source.clone().finalize()));
            hashed = upto;
        }
        self.source.update(&chunk[hashed..]);
        // No delivered body can exceed its serialized page. Only windows
        // intersecting this chunk can contribute bytes to their digest.
        let first = offset.saturating_sub(MAX_SERIALIZED_RANGE_BYTES as u64);
        for (&(lo, hi), hash) in self.windows.range_mut((first, 0)..(end, 0)) {
            if hi > offset {
                hash.update(&chunk[lo.saturating_sub(offset) as usize..(hi.min(end) - offset) as usize]);
            }
        }
    }

    pub fn delivered(self, page: &Value) -> Option<LiveLineRead> {
        let bytes = page["file_bytes"].as_u64()?;
        let mut windows = Vec::new();
        let mut has_lines = false;
        for row in page["results"].as_array()? {
            if Row::row_status(row) != Some(Status::Ok) { continue; }
            let Some(body) = row["text"].as_str().map(str::as_bytes) else { continue };
            let kind = row["selector"]["kind"].as_str()?;
            // A byte request at EOF can return an empty body beside a valid line.
            if body.is_empty() || !matches!(kind, "lines" | "bytes") { continue; }
            let start = row["canonical_range"]["start"].as_u64()?;
            let end = row["canonical_range"]["end"].as_u64()?;
            if start >= end || end > bytes || end - start != body.len() as u64
                || row["exact_bytes"].as_u64()? != end - start
            {
                return None;
            }
            let delivery = if kind == "bytes" {
                Delivery::Bytes
            } else if Row::is_complete_row(row) {
                Delivery::Lines
            } else {
                let next = &row["continuation"];
                let until = next["end"].as_u64()?;
                if next["kind"] != "bytes" || next["start"].as_u64()? != end || until <= end || until > bytes {
                    return None;
                }
                Delivery::Prefix { until }
            };
            has_lines |= kind == "lines";
            windows.push(Window(start, end, hex::encode(Sha256::digest(body)), delivery));
        }
        if windows.is_empty() { return None; }
        Some(LiveLineRead {
            uri: PathUri::parse(page["canonical_uri"].as_str()?).ok()?.to_string(),
            revision: page["file_revision"].as_str()?.to_owned(),
            bytes, scan_sha256: has_lines.then(|| hex::encode(self.source.finalize())), windows,
        })
    }
}

impl LiveLineRead {
    /// The hash of the current file and whether all of it was read, if the reads support
    /// the lines. Without lines, all of the file must have been read.
    ///
    /// One bounded pass rebuilds the line boundaries, hashes all candidate bodies, and
    /// hashes the file up to the length that each read saw. A file may grow after a read:
    /// its first bytes, up to that length, must still have the hash of that read, and a
    /// cited line must end inside them. Live pages never make a file fully read.
    /// The caller passes only reads of this file; they may name it differently.
    pub async fn covered_revision(
        fs: &dyn ExecutorFileSystem, path: &PathUri, reads: &[&Self], snapshots: &[SnapshotRead<'_>],
        lines: &[(usize, usize)],
    ) -> Result<(String, bool), ReadGap> {
        let cancel = CancellationToken::new();
        let mut attempt = 1;
        loop {
            let mut reader = Reader::new(fs, path, &cancel, None);
            let result = Self::cover(&mut reader, reads, snapshots, lines).await;
            if result != Err(ReadGap::Changing) || attempt == SOURCE_READ_ATTEMPTS { return result; }
            source_settled(&cancel).await;
            attempt += 1;
        }
    }

    async fn cover(
        reader: &mut Reader<'_>, reads: &[&Self], snapshots: &[SnapshotRead<'_>], lines: &[(usize, usize)],
    ) -> Result<(String, bool), ReadGap> {
        if lines.iter().any(|&(start, end)| start == 0 || start > end) {
            return Err(ReadGap::Uncovered);
        }
        // The scan hashes only for a line selection. Any line will do for a whole file.
        let selectors = if lines.is_empty() { &[(1, 1)] } else { lines }.iter()
            .map(|&(start, end)| FileSelector::Exact(Selector::Lines { start, end }))
            .collect::<Vec<_>>();
        let first = match reader.read(0, FILE_RANGE_MAX_BYTES).await {
            Ok(first) => first,
            Err(_) => return Err(ReadGap::of_read(reader)),
        };
        let size = reader.size.ok_or(ReadGap::Unreadable)?;
        let Some(revision) = reader.revision.clone().filter(|revision| size <= SCAN_BYTES && !revision.is_empty())
        else {
            return Err(ReadGap::Unreadable);
        };
        if snapshots.is_empty() && !reads.iter().any(|read| read.scan_sha256.is_some()) {
            return Err(ReadGap::Uncovered);
        }
        // A file that replaced the one that was read is not a later state of it.
        let stands = |read: &Self| read.bytes <= size && FileRevision::same_file(&read.revision, &revision);
        let mut scan = LineScan::default();
        let mut hash_prefix = |bytes: u64| {
            // The scan has no chunk that ends at zero.
            scan.prefixes.insert(bytes, (bytes == 0).then(|| hex::encode(Sha256::digest([]))));
        };
        for read in snapshots.iter().filter(|read| read.bytes <= size) { hash_prefix(read.bytes); }
        for read in reads.iter().filter(|read| stands(read) && read.scan_sha256.is_some()) { hash_prefix(read.bytes); }
        for read in reads.iter().filter(|read| stands(read)) {
            for &Window(lo, hi, _, _) in &read.windows {
                if lo >= hi || hi > read.bytes || hi - lo > MAX_SERIALIZED_RANGE_BYTES as u64 {
                    return Err(ReadGap::Uncovered);
                }
                scan.windows.entry((lo, hi)).or_default();
            }
        }
        if scan.prefixes.is_empty() { return Err(ReadGap::Changed); }
        let index = match Index::scan(reader, &selectors, size, first, Some(&mut scan)).await {
            Ok(index) if index.refusal.is_none() => index,
            Ok(_) => return Err(ReadGap::Unreadable),
            Err(_) => return Err(ReadGap::of_read(reader)),
        };
        let hash = hex::encode(scan.source.finalize());
        // Byte pages can fill a line selection's suffix, never establish
        // another citation just because some unrelated line was delivered.
        let mut selected = Vec::new();
        let mut matched = Vec::new();
        let mut changed = false;
        let starts_file = |bytes: u64, digest: &str|
            scan.prefixes.get(&bytes).and_then(Option::as_deref) == Some(digest);
        for read in snapshots {
            if starts_file(read.bytes, read.sha256) {
                selected.extend_from_slice(read.ranges);
            } else {
                changed = true;
            }
        }
        let snapshot_bytes = crate::normalize_byte_ranges_with_fit(selected.clone(), |_, _| true);
        matched.extend_from_slice(&snapshot_bytes);
        // Only a read of the file at its present length can reach its end.
        let whole = snapshot_bytes == [(0, size)];
        for read in reads {
            if !stands(read) || read.scan_sha256.as_ref().is_some_and(|digest| !starts_file(read.bytes, digest)) {
                changed = true;
                continue;
            }
            for Window(lo, hi, body, delivery) in &read.windows {
                let window = scan.windows.get(&(*lo, *hi)).ok_or(ReadGap::Uncovered)?;
                if hex::encode(window.clone().finalize()) != *body {
                    changed = true;
                    continue;
                }
                match delivery {
                    Delivery::Bytes => {}
                    Delivery::Lines | Delivery::Prefix { .. } if read.scan_sha256.is_none() => continue,
                    Delivery::Lines => selected.push((*lo, *hi)),
                    Delivery::Prefix { until } if *hi < *until && *until <= read.bytes => selected.push((*lo, *until)),
                    Delivery::Prefix { .. } => return Err(ReadGap::Uncovered),
                }
                matched.push((*lo, *hi));
            }
        }
        let selected = crate::normalize_byte_ranges_with_fit(selected, |_, _| true);
        let covered = crate::normalize_byte_ranges_with_fit(matched, |_, _| true);
        let complete = if lines.is_empty() { whole } else {
            lines.iter().copied().all(|(start, end)| end <= index.lines
                && index.range(start, end, size).is_some_and(|range| {
                    [&selected, &covered].iter().all(|windows| windows.iter()
                        .any(|&(lo, hi)| lo <= range.start && range.end <= hi))
                }))
        };
        if !complete {
            // Something still stands, so the rest of the file was not read.
            let partly = lines.is_empty() && !snapshot_bytes.is_empty();
            return Err(if changed && !partly { ReadGap::Changed } else { ReadGap::Uncovered });
        }
        // A replacement while the last page's handle was open is only observable on reopen.
        // The chunks of a file that grew during the scan must read the same again.
        if reader.read(0, 1).await.is_err() || reader.settle().await.is_err() {
            return Err(ReadGap::of_read(reader));
        }
        // It is longer than `size` by now, so nobody has read all of it.
        let grown = reader.grown_to().is_some();
        if lines.is_empty() && grown { return Err(ReadGap::Changing); }
        Ok((hash, whole && !grown))
    }
}
