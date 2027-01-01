//! Canonical storage bounds, line indexing and unavailable-range accounting.
use codex_tools::CanonicalByteRange;
use codex_tools::CanonicalToolResult;

use crate::{
    MAX_RAW_OUTPUT_ARTIFACT_BYTES, MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD,
    MAX_RETAINED_ARTIFACT_BYTES_TOTAL, ReadToolOutputError,
};

pub(crate) fn normalized_unavailable_ranges(
    canonical_bytes: u64,
    canonical_ranges: &[CanonicalByteRange],
    retained_bytes: u64,
) -> Vec<CanonicalByteRange> {
    let mut ranges = canonical_ranges
        .iter()
        .map(|range| {
            CanonicalByteRange::new(
                range.start.min(canonical_bytes),
                range.end.min(canonical_bytes),
            )
        })
        .filter(|range| !range.is_empty())
        .collect::<Vec<_>>();
    if retained_bytes < canonical_bytes {
        ranges.push(CanonicalByteRange::new(retained_bytes, canonical_bytes));
    }
    ranges.sort_unstable_by_key(|range| (range.start, range.end));
    let mut normalized: Vec<CanonicalByteRange> = Vec::new();
    for range in ranges {
        if let Some(previous) = normalized.last_mut()
            && range.start <= previous.end
        {
            previous.end = previous.end.max(range.end);
            continue;
        }
        normalized.push(range);
    }
    normalized
}

// The dense line index must never become an unbounded second representation
// of a newline-dense result.
pub(crate) const MAX_CANONICAL_LINE_OFFSETS: usize = 1024 * 1024;
pub(crate) const MAX_CANONICAL_METADATA_BYTES: u64 = 32 * 1024 * 1024;
pub(crate) const METADATA_TOO_LARGE: &str = "artifact metadata exceeds its bounded representation";

// A trailing LF terminates the last line; it does not start an empty one.
fn line_break_bytes(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.len().saturating_sub(1)]
}

fn canonical_line_count(bytes: &[u8]) -> Result<usize, ReadToolOutputError> {
    let mut count = 1;
    for chunk in line_break_bytes(bytes).chunks(64 * 1024) {
        count += memchr::memchr_iter(b'\n', chunk).count();
        if count > MAX_CANONICAL_LINE_OFFSETS {
            return Err(ReadToolOutputError::Io(
                "artifact line index exceeds its bounded representation; exact capture unavailable"
                    .into(),
            ));
        }
    }
    Ok(count)
}

// The detached storage owner needs canonical bytes and recovery addresses, not
// the producer's JSON DOM. Keep that DOM with the projection owner only.
pub(crate) fn canonical_staged_len(canonical: &CanonicalToolResult) -> usize {
    canonical.bytes.len().min(
        MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD
            .min(MAX_RETAINED_ARTIFACT_BYTES_TOTAL)
            .min(canonical.exact_bytes) as usize,
    )
}

pub(crate) async fn canonical_storage_snapshot(canonical: &CanonicalToolResult) -> CanonicalToolResult {
    let retained = &canonical.bytes[..canonical_staged_len(canonical)];
    let mut bytes = Vec::with_capacity(retained.len());
    // The producer still owns its borrowed projection bytes; copy only the
    // retainable prefix and keep the executor responsive during large copies.
    for chunk in retained.chunks(4 * 1024 * 1024) {
        if !bytes.is_empty() {
            tokio::task::yield_now().await;
        }
        bytes.extend_from_slice(chunk);
    }
    CanonicalToolResult {
        kind: canonical.kind,
        bytes,
        value: None,
        sha256: canonical.sha256.clone(),
        exact_bytes: canonical.exact_bytes,
        approximate_tokens: canonical.approximate_tokens,
        complete: canonical.complete,
        unavailable_ranges: canonical.unavailable_ranges.clone(),
        json_pointers: canonical.json_pointers.clone(),
        sections: canonical.sections.clone(),
    }
}

#[derive(Debug)]
pub(crate) struct CanonicalMetadataBudget {
    invariant_bytes: u64,
    line_count: Option<usize>,
}

impl CanonicalMetadataBudget {
    pub(super) fn new(canonical: &CanonicalToolResult, address_budget: u64) -> Result<Self, String> {
        let line_count = canonical_line_count(&canonical.bytes).ok();
        let invariant_bytes = address_budget.saturating_add(line_count.unwrap_or(0) as u64 * 21);
        if invariant_bytes > MAX_CANONICAL_METADATA_BYTES {
            return Err(METADATA_TOO_LARGE.into());
        }
        Ok(Self { invariant_bytes, line_count })
    }

    pub(crate) fn for_segments(&self, segments: usize) -> Result<u64, String> {
        let bytes = self.invariant_bytes.saturating_add((segments as u64).saturating_mul(256));
        if bytes > MAX_CANONICAL_METADATA_BYTES {
            return Err(METADATA_TOO_LARGE.into());
        }
        Ok(bytes)
    }

    pub(crate) fn staged_end(&self, staged_len: usize, existing_bytes: Option<u64>) -> Result<usize, String> {
        let start = existing_bytes.unwrap_or_default();
        let count = (staged_len as u64)
            .saturating_sub(start)
            .div_ceil(MAX_RAW_OUTPUT_ARTIFACT_BYTES as u64)
            .max(u64::from(existing_bytes.is_none()));
        let budget = self.for_segments(count as usize)?;
        let ceiling = MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD.min(MAX_RETAINED_ARTIFACT_BYTES_TOTAL);
        Ok((staged_len as u64)
            .min(start.saturating_add(ceiling.saturating_sub(budget))) as usize)
    }

    pub(crate) fn line_starts(&self, retained: &[u8], canonical_len: usize) -> Vec<u64> {
        // Every retained body is a prefix of the immutable admitted bytes, so
        // its line count cannot exceed the bounded count already computed.
        self.line_count.map_or_else(Vec::new, |count| {
            canonical_line_starts_with_count(retained, (retained.len() == canonical_len).then_some(count))
        })
    }
}


pub(super) fn canonical_address_budget(canonical: &CanonicalToolResult) -> Result<u64, String> {
    struct Counter(u64);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len() as u64);
            if self.0 > MAX_CANONICAL_METADATA_BYTES {
                return Err(std::io::Error::other(METADATA_TOO_LARGE));
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    // These fields are unchanged by prefix staging. Count them once, before
    // cloning; the storage worker adds only the index it can actually store.
    let mut bytes = Counter(4096 + 256);
    serde_json::to_writer(&mut bytes, &canonical.json_pointers)
        .map_err(|error| error.to_string())?;
    serde_json::to_writer(&mut bytes, &canonical.sections).map_err(|error| error.to_string())?;
    serde_json::to_writer(&mut bytes, &canonical.unavailable_ranges)
        .map_err(|error| error.to_string())?;
    Ok(bytes.0)
}

pub(crate) fn canonical_line_starts(bytes: &[u8]) -> Result<Vec<u64>, ReadToolOutputError> {
    Ok(canonical_line_starts_with_count(bytes, Some(canonical_line_count(bytes)?)))
}

fn canonical_line_starts_with_count(bytes: &[u8], count: Option<usize>) -> Vec<u64> {
    // The full input's count is exact, but a retained prefix may have fewer lines.
    if count == Some(1) {
        return vec![0];
    }
    let mut starts = Vec::with_capacity(count.unwrap_or(1));
    starts.push(0);
    let body = line_break_bytes(bytes);
    // Restarting a vector search for every LF costs more on dense inputs.
    if count.is_some_and(|lines| lines <= body.len() / 16) {
        starts.extend(memchr::memchr_iter(b'\n', body).map(|index| index as u64 + 1));
    } else {
        starts.extend(
            bytes
                .iter()
                .enumerate()
                .filter_map(|(index, byte)| (*byte == b'\n').then_some(index as u64 + 1))
                .filter(|offset| *offset < bytes.len() as u64),
        );
    }
    starts
}
