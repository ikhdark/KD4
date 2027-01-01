//! Bind live line selections and text continuations to rechecked source and body hashes.
use std::collections::BTreeMap;

use codex_file_system::{ExecutorFileSystem, FILE_RANGE_MAX_BYTES};
use codex_utils_path_uri::PathUri;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::scan::{Index, Reader, SCAN_BYTES};
use super::{FileSelector, MAX_SERIALIZED_RANGE_BYTES};
use crate::{ToolOutputSelector as Selector, ToolOutputSelectorResult as Row, ToolOutputSelectorStatus as Status};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LiveLineRead {
    pub uri: String,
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

/// A revision is a weak metadata token. The scan binds the line index to
/// content; the later reads that populate each row must also match that content.
#[derive(Default)]
pub struct LineScan {
    source: Sha256,
    windows: BTreeMap<(u64, u64), Sha256>,
}

impl LineScan {
    pub(super) fn update(&mut self, offset: u64, chunk: &[u8]) {
        self.source.update(chunk);
        let end = offset + chunk.len() as u64;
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
    /// The caller passes only reads of this file; they may name it differently.
    pub async fn covered_revision(
        fs: &dyn ExecutorFileSystem, path: &PathUri, reads: &[&Self], lines: &[(usize, usize)],
    ) -> Option<String> {
        if lines.is_empty() || lines.iter().any(|&(start, end)| start == 0 || start > end) {
            return None;
        }
        let selectors = lines.iter().map(|&(start, end)| FileSelector::Exact(
            Selector::Lines { start, end },
        )).collect::<Vec<_>>();
        let cancel = CancellationToken::new();
        let mut reader = Reader {
            fs, path, cancellation_token: &cancel, revision: None, size: None,
        };
        let first = reader.read(0, FILE_RANGE_MAX_BYTES).await.ok()?;
        let (size, revision) = (reader.size?, reader.revision.as_deref()?);
        if size > SCAN_BYTES || revision.is_empty() { return None; }
        let candidates = reads.iter().filter(|read| {
            read.revision == revision && read.bytes == size
        }).collect::<Vec<_>>();
        if !candidates.iter().any(|read| read.scan_sha256.is_some()) { return None; }
        let mut scan = LineScan::default();
        for read in &candidates {
            for &Window(lo, hi, _, _) in &read.windows {
                if lo >= hi || hi > size || hi - lo > MAX_SERIALIZED_RANGE_BYTES as u64 { return None; }
                scan.windows.entry((lo, hi)).or_default();
            }
        }
        if scan.windows.is_empty() { return None; }
        let index = Index::scan(&mut reader, &selectors, size, first, Some(&mut scan)).await.ok()?;
        if index.refusal.is_some() { return None; }
        let hash = hex::encode(scan.source.finalize());
        // Byte pages can fill a line selection's suffix, never establish
        // another citation just because some unrelated line was delivered.
        let mut selected = Vec::new();
        let mut matched = Vec::new();
        for read in candidates {
            if read.scan_sha256.as_ref().is_some_and(|digest| digest != &hash) { continue; }
            for Window(lo, hi, body, delivery) in &read.windows {
                let window = scan.windows.get(&(*lo, *hi))?;
                if hex::encode(window.clone().finalize()) != *body { continue; }
                match delivery {
                    Delivery::Bytes => {}
                    Delivery::Lines | Delivery::Prefix { .. } if read.scan_sha256.is_none() => continue,
                    Delivery::Lines => selected.push((*lo, *hi)),
                    Delivery::Prefix { until } if *hi < *until && *until <= size => selected.push((*lo, *until)),
                    Delivery::Prefix { .. } => return None,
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
        // A replacement while the last page's handle was open is only
        // observable on reopen. Check the same revision before accepting.
        (complete && reader.read(0, 1).await.is_ok()).then_some(hash)
    }
}
