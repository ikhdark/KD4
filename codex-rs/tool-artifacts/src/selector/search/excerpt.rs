//! Owns the bytes shown around matches whose lines are too large to deliver.
//!
//! Excerpts only fill what a finished response leaves of its budget. They come after every
//! selector and after the record of what is still to be read, so they displace neither.

use std::collections::BTreeMap;

use codex_tools::CanonicalByteRange;
use serde_json::Value;

use super::hydration::SearchHydration;
use crate::ToolOutputSelector;

const EACH_SIDE: u64 = 256;
/// For one response. Dense matches share their surroundings.
pub(crate) const EXCERPT_BYTES: u64 = 4096;
pub(crate) const EXCERPTS_ONLY: &str =
    "Some matching lines exceed this budget: hydrated_ranges holds only the bytes around those matches. Read missing_context for the whole lines; the search continuation starts after the delivered matches.";

/// Separate windows around the matches of a search `value` that lie in its missing context,
/// in source order. `budget` is what this response can still spend.
pub(crate) fn excerpt_windows(value: &Value, budget: &mut u64) -> Vec<CanonicalByteRange> {
    let bounds = |range: &Value, start: &str, end: &str| Some((range[start].as_u64()?, range[end].as_u64()?));
    let rows = |name: &str| value[name].as_array().into_iter().flatten();
    let mut windows = Vec::<CanonicalByteRange>::new();
    for (lines_start, lines_end) in rows("missing_context")
        .filter(|missing| missing["kind"] == "bytes")
        .filter_map(|missing| bounds(missing, "start", "end"))
    {
        for (start, end) in rows("matches").filter_map(|hit| bounds(hit, "start_byte", "end_byte")) {
            if start < lines_start || end > lines_end {
                continue;
            }
            // A regex can match most of the line itself. Keep where such a match begins.
            let end = end.min(start + 2 * EACH_SIDE).saturating_add(EACH_SIDE).min(lines_end);
            let start = start.saturating_sub(EACH_SIDE).max(lines_start);
            let previous = windows.last_mut().filter(|previous| previous.start <= start && start <= previous.end);
            let covered = previous.as_ref().map_or(start, |previous| previous.end);
            let Some(left) = budget.checked_sub(end.saturating_sub(covered)) else { return windows };
            *budget = left;
            match previous {
                Some(previous) => previous.end = previous.end.max(end),
                None => windows.push(CanonicalByteRange::new(start, end)),
            }
        }
    }
    windows
}

/// The part of a window's `bytes` that starts and ends between characters.
pub(crate) fn whole_characters(window: CanonicalByteRange, bytes: &[u8]) -> CanonicalByteRange {
    let continues = |byte: &&u8| **byte & 0xc0 == 0x80;
    let cut = bytes.iter().take(3).take_while(continues).count();
    let kept = match std::str::from_utf8(&bytes[cut..]) {
        Err(error) if error.error_len().is_none() => cut + error.valid_up_to(),
        _ => bytes.len(),
    };
    CanonicalByteRange::new(window.start + cut as u64, window.start + kept as u64)
}

pub(crate) fn push_excerpts(value: &mut Value, excerpts: Vec<Value>) {
    if let Some(ranges) = value["hydrated_ranges"].as_array_mut() {
        ranges.extend(excerpts);
    }
}

/// What a handler adds to a response after it was measured. Above its budget, the handler
/// selects again with a smaller one and loses results that had fitted.
const HANDLER_RESERVE: usize = 1024;

/// What a finished snapshot response can still grow by.
pub(crate) struct ExcerptRoom {
    source_bytes: u64,
    /// Serialized.
    wire_bytes: usize,
}

impl ExcerptRoom {
    pub(crate) fn new(source_bytes: u64, wire_bytes: usize) -> Self {
        Self {
            source_bytes: EXCERPT_BYTES.min(source_bytes),
            wire_bytes: wire_bytes.saturating_sub(HANDLER_RESERVE),
        }
    }

    /// Adds excerpts to one search `value`. Its message must become [`EXCERPTS_ONLY`] when
    /// this returns true.
    pub(crate) fn fill(&mut self, value: &mut Value, snapshot: &[u8]) -> bool {
        if value.get("missing_context").is_none() {
            return false;
        }
        let Some(mut room) = self.wire_bytes.checked_sub(EXCERPTS_ONLY.len()) else { return false };
        let mut added = Vec::new();
        for window in excerpt_windows(value, &mut self.source_bytes) {
            let Some(bytes) = snapshot.get(window.start as usize..window.end as usize) else { break };
            let window = whole_characters(window, bytes);
            if window.is_empty() {
                continue;
            }
            let selector = ToolOutputSelector::Bytes { start: window.start, end: window.end };
            let part = SearchHydration::new(&selector, window, false, snapshot, room, &mut BTreeMap::new());
            // One more for the comma between two ranges.
            let Some((part, left)) = part.and_then(|part| {
                let left = room.checked_sub(part.serialized_bytes + 1)?;
                Some((part, left))
            }) else {
                break;
            };
            room = left;
            added.push(part.materialize(snapshot));
        }
        if added.is_empty() {
            return false;
        }
        push_excerpts(value, added);
        self.wire_bytes = room;
        true
    }
}