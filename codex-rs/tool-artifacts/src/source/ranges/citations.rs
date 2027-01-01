//! Bind live line selections and text continuations to rechecked source and body hashes.
use std::collections::BTreeMap;

use codex_file_system::{ExecutorFileSystem, FILE_RANGE_MAX_BYTES};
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
    // Provenance only. The digests decide whether the read still applies.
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

/// Why earlier reads do not support cited lines of the current file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadGap {
    /// The bytes before the end of the file that was read are not the same now.
    Changed,
    /// The file changed during every attempt to check it.
    Changing,
    Uncovered,
    Unreadable,
}

impl ReadGap {
    fn of_read(reader: &Reader<'_>) -> Self {
        if reader.changed { Self::Changing } else { Self::Unreadable }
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
    /// Rebuild requested line boundaries and hash all candidate bodies in
    /// one bounded, revision-checked pass. No whole-file credit or snapshot.
    /// A file may grow after a read: its first bytes, up to the size that was
    /// read, must still have the hash of that read. Returns the current hash.
    /// The caller passes only reads of this file; they may name it differently.
    pub async fn covered_revision(
        fs: &dyn ExecutorFileSystem, path: &PathUri, reads: &[&Self], lines: &[(usize, usize)],
    ) -> Result<String, ReadGap> {
        let cancel = CancellationToken::new();
        let mut attempt = 1;
        loop {
            let mut reader = Reader {
                fs, path, cancellation_token: &cancel, revision: None, size: None, changed: false,
            };
            let result = Self::cover(&mut reader, reads, lines).await;
            if result != Err(ReadGap::Changing) || attempt == SOURCE_READ_ATTEMPTS { return result; }
            source_settled(&cancel).await;
            attempt += 1;
        }
    }

    async fn cover(
        reader: &mut Reader<'_>, reads: &[&Self], lines: &[(usize, usize)],
    ) -> Result<String, ReadGap> {
        if lines.is_empty() || lines.iter().any(|&(start, end)| start == 0 || start > end) {
            return Err(ReadGap::Uncovered);
        }
        let selectors = lines.iter().map(|&(start, end)| FileSelector::Exact(
            Selector::Lines { start, end },
        )).collect::<Vec<_>>();
        let first = match reader.read(0, FILE_RANGE_MAX_BYTES).await {
            Ok(first) => first,
            Err(_) => return Err(ReadGap::of_read(reader)),
        };
        let size = reader.size.ok_or(ReadGap::Unreadable)?;
        if size > SCAN_BYTES || reader.revision.as_deref().is_none_or(str::is_empty) {
            return Err(ReadGap::Unreadable);
        }
        if !reads.iter().any(|read| read.scan_sha256.is_some()) { return Err(ReadGap::Uncovered); }
        let mut scan = LineScan::default();
        for read in reads.iter().filter(|read| read.bytes <= size) {
            if read.scan_sha256.is_some() { scan.prefixes.insert(read.bytes, None); }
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
        for read in reads {
            if read.bytes > size || read.scan_sha256.as_ref().is_some_and(|digest|
                scan.prefixes.get(&read.bytes).and_then(Option::as_ref) != Some(digest))
            {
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
        let complete = lines.iter().copied().all(|(start, end)| end <= index.lines
            && index.range(start, end, size).is_some_and(|range| {
                [&selected, &covered].iter().all(|windows| windows.iter()
                    .any(|&(lo, hi)| lo <= range.start && range.end <= hi))
            }));
        if !complete {
            return Err(if changed { ReadGap::Changed } else { ReadGap::Uncovered });
        }
        // A replacement while the last page's handle was open is only
        // observable on reopen. Check the same revision before accepting.
        match reader.read(0, 1).await {
            Ok(_) => Ok(hash),
            Err(_) => Err(ReadGap::of_read(reader)),
        }
    }
}
