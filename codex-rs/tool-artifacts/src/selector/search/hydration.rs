//! Owns the price of the context bodies attached to a search page.

use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_protocol::artifact::script_pages::serialized_len;
use codex_tools::CanonicalByteRange;
use serde_json::Value;

use crate::ToolOutputSelector;

/// A priced hydration fragment. Keep its envelope separate from the body so
/// rejected pages never allocate or serialize the underlying source.
pub(super) struct SearchHydration {
    envelope: Value,
    range: CanonicalByteRange,
    body: Option<(bool, usize)>, // (UTF-8, JSON-encoded content bytes)
    pub(super) serialized_bytes: usize,
}

impl SearchHydration {
    pub(super) fn new(
        selector: &ToolOutputSelector,
        range: CanonicalByteRange,
        shared: bool,
        snapshot: &[u8],
        ceiling: usize,
        body_costs: &mut BTreeMap<(u64, u64), (bool, usize)>,
    ) -> Option<Self> {
        if !shared && range.len() > ceiling as u64 {
            return None;
        }
        let mut envelope = serde_json::json!({
            "selector": selector, "canonical_range": range, "exact_bytes": range.len(),
        });
        let body = if shared {
            envelope["shared"] = Value::Bool(true);
            None
        } else {
            let cost = *body_costs.entry((range.start, range.end)).or_insert_with(|| {
                let exact = &snapshot[range.start as usize..range.end as usize];
                if std::str::from_utf8(exact).is_ok() {
                    let escaped = exact.iter().map(|byte| match byte {
                        b'"' | b'\\' | b'\x08' | b'\x0c' | b'\n' | b'\r' | b'\t' => 2,
                        0..=31 => 6,
                        _ => 1,
                    }).sum::<usize>();
                    (true, escaped)
                } else {
                    (false, exact.len().div_ceil(3).saturating_mul(4))
                }
            });
            envelope[if cost.0 { "text" } else { "data_base64" }] = Value::String(String::new());
            Some(cost)
        };
        let serialized_bytes = serialized_len(&envelope).ok()?.saturating_add(body.map_or(0, |(_, len)| len));
        Some(Self { envelope, range, body, serialized_bytes })
    }

    pub(super) fn source_bytes(&self) -> u64 {
        self.body.map_or(0, |_| self.range.len())
    }

    pub(super) fn materialize(mut self, snapshot: &[u8]) -> Value {
        if let Some((text, _)) = self.body {
            let bytes = &snapshot[self.range.start as usize..self.range.end as usize];
            if text {
                self.envelope["text"] = Value::String(String::from_utf8_lossy(bytes).into_owned());
            } else {
                self.envelope["data_base64"] = Value::String(BASE64_STANDARD.encode(bytes));
            }
        }
        self.envelope
    }
}

/// Each overlap part refers to one earlier UTF-8 body in this response.
/// Compare the whole and split forms by wire size so a reference does not
/// waste budget, but permit even a small reference when source bytes run out.
pub(super) fn price_search_hydration(
    child: &ToolOutputSelector,
    range: CanonicalByteRange,
    delivered: &[(u64, u64)],
    snapshot: &[u8],
    wire_ceiling: usize,
    source_ceiling: u64,
    body_costs: &mut BTreeMap<(u64, u64), (bool, usize)>,
) -> Option<Vec<SearchHydration>> {
    let whole = (range.len() <= source_ceiling)
        .then(|| SearchHydration::new(child, range, false, snapshot, wire_ceiling, body_costs))
        .flatten()
        .filter(|part| part.serialized_bytes <= wire_ceiling);
    let mut split = Vec::new();
    let mut cursor = range.start;
    let mut remaining = source_ceiling;
    let mut found_shared = false;
    for &(body_start, body_end) in delivered {
        let left = body_start.max(cursor);
        let right = body_end.min(range.end);
        let boundary = |offset| {
            offset == body_start || offset == body_end
                || snapshot.get(offset as usize).is_some_and(|byte| byte & 0xc0 != 0x80)
        };
        if left >= right
            || (whole.is_some() && right - left < 256)
            || !boundary(left)
            || !boundary(right)
        {
            continue;
        }
        if cursor < left {
            let uncovered = CanonicalByteRange::new(cursor, left);
            if uncovered.len() > remaining { return whole.map(|whole| vec![whole]); }
            let Some(part) = SearchHydration::new(
                &ToolOutputSelector::Bytes { start: cursor, end: left }, uncovered, false,
                snapshot, wire_ceiling, body_costs,
            ) else { return whole.map(|whole| vec![whole]); };
            split.push(part);
            remaining -= uncovered.len();
        }
        let start = left.max(cursor);
        let selector = ToolOutputSelector::Bytes { start, end: right };
        // An exact shared range keeps its original line selector identity.
        split.push(SearchHydration::new(
            if start == range.start && right == range.end { child } else { &selector },
            CanonicalByteRange::new(start, right), true, snapshot, wire_ceiling, body_costs,
        )?);
        found_shared = true;
        cursor = right;
    }
    if !found_shared {
        return whole.map(|whole| vec![whole]);
    }
    if cursor < range.end {
        let tail = CanonicalByteRange::new(cursor, range.end);
        if tail.len() > remaining { return whole.map(|whole| vec![whole]); }
        let Some(part) = SearchHydration::new(
            &ToolOutputSelector::Bytes { start: tail.start, end: tail.end }, tail, false,
            snapshot, wire_ceiling, body_costs,
        ) else { return whole.map(|whole| vec![whole]); };
        split.push(part);
    }
    let split_bytes = split.iter().map(|part| part.serialized_bytes).sum::<usize>()
        .saturating_add(split.len().saturating_sub(1));
    if let Some(whole) = whole && (whole.serialized_bytes <= split_bytes || split_bytes > wire_ceiling) {
        return Some(vec![whole]);
    }
    (split_bytes <= wire_ceiling).then_some(split)
}
