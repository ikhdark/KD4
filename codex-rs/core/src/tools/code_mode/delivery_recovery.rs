//! Exact artifact recovery coverage, independent of cell and dispatch ownership.

use codex_tool_artifacts::{HistoricalAuthenticity, ToolOutputSelectorResult, ToolOutputSelectorStatus};
use serde_json::Value as JsonValue;

/// Only the native retained-log envelope can turn an incomplete page into
/// scoped recovery. Its hash binds pages; it does not authenticate the log.
pub(super) fn retained_command_log(value: &JsonValue) -> Option<u64> {
    let bytes = value["canonical_bytes"].as_u64()?;
    let hash = value["canonical_sha256"].as_str()?;
    if value["historical_authenticity"] != HistoricalAuthenticity::Unverified.as_str()
        || value["retained_artifact_complete"] != true
        || !value["complete"].is_boolean()
        || value["delivered_selection_complete"] != value["complete"]
        || value.get("unavailable_ranges").is_some()
        || value.get("continuation_stop").is_some()
        || !value["artifact_id"].as_str().is_some_and(|id| !id.is_empty())
        || hash.len() != 64
        || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    Some(bytes)
}

fn exact_body(row: &JsonValue, count: u64) -> bool {
    row["exact_bytes"].as_u64() == Some(count) && match (row["text"].as_str(), row["data_base64"].as_str()) {
        (Some(text), None) => text.len() as u64 == count,
        (None, Some(encoded)) => {
            let padding = encoded.bytes().rev().take_while(|&b| b == b'=').count();
            padding <= 2 && encoded.len() % 4 == 0
                && (encoded.len() / 4 * 3).checked_sub(padding).map(|n| n as u64) == Some(count)
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct LineCursor {
    start: u64,
    end: u64,
    offset: u64,
}

#[derive(Clone, Copy)]
pub(super) struct LinePage {
    cursor: LineCursor,
    delivered_end: u64,
    required_end: u64,
    next: Option<LineCursor>,
}

impl LinePage {
    pub(super) fn read(row: &JsonValue, bytes: u64) -> Option<Self> {
        let selector = &row["selector"];
        let start = selector["start"].as_u64()?;
        let end = selector["end"].as_u64()?;
        let offset = row["canonical_range"]["start"].as_u64()?;
        let delivered_end = row["canonical_range"]["end"].as_u64()?;
        let count = delivered_end.checked_sub(offset)?;
        if selector["kind"] != "lines" || start == 0 || start > end || delivered_end > bytes
            || !exact_body(row, count)
        {
            return None;
        }
        let cursor = LineCursor { start, end, offset };
        let next = &row["continuation"];
        let (required_end, next) = match ToolOutputSelectorResult::row_status(row)? {
            ToolOutputSelectorStatus::Ok if row["complete"] == true && next.is_null()
                && (count != 0 || bytes == 0) => {
                (delivered_end, None)
            }
            ToolOutputSelectorStatus::Ok if row["complete"] == false
                && next["kind"] == "lines" && next["end"].as_u64() == Some(end)
                && delivered_end < bytes => {
                let resume = next["start"].as_u64()?;
                // After an earlier selector spent the budget, a later group
                // may have delivered zero lines. Keep that entire cursor owed.
                if resume < start || resume > end || resume - start > count
                    || (resume == start) != (count == 0)
                {
                    return None;
                }
                (delivered_end, Some(LineCursor { start: resume, end, offset: delivered_end }))
            }
            ToolOutputSelectorStatus::SelectorTooLarge if row["complete"] == false
                && row["text"] == "" && next["kind"] == "bytes"
                && next["start"].as_u64() == Some(offset) => {
                let limit = next["end"].as_u64()?;
                if limit <= offset || limit > bytes {
                    return None;
                }
                (limit, None)
            }
            _ => return None,
        };
        Some(Self { cursor, delivered_end, required_end, next })
    }
}

pub(super) fn command_log_byte_range(row: &JsonValue, bytes: u64) -> Option<(u64, u64)> {
    let selector = &row["selector"];
    let start = selector["start"].as_u64()?;
    let end = selector["end"].as_u64()?;
    if selector["kind"] != "bytes" || start > end || end > bytes {
        return None;
    }
    let next = row.get("continuation");
    let range = &row["canonical_range"];
    let observed_end = range["end"].as_u64()?;
    let count = observed_end.checked_sub(start)?;
    if ToolOutputSelectorResult::row_status(row)? != ToolOutputSelectorStatus::Ok
        || range["start"].as_u64() != Some(start)
        || observed_end > end
        || !exact_body(row, count)
    {
        return None;
    }
    if observed_end == end {
        if row["complete"] != true || next.is_some() {
            return None;
        }
    } else if row["complete"] != false
        || count == 0
        || !next.is_some_and(|cursor| {
            cursor["kind"] == "bytes"
                && cursor["start"].as_u64() == Some(observed_end)
                && cursor["end"].as_u64() == Some(end)
        })
    {
        return None;
    }
    Some((start, observed_end))
}

/// An omitted byte window or an oversized first line contributes no delivered
/// bytes. Only these exact, native recovery cases may scope a failed read.
pub(crate) fn recoverable_command_log_byte_omissions(value: &JsonValue) -> Option<Vec<(u64, u64)>> {
    let bytes = retained_command_log(value)?;
    if value["complete"] != false {
        return None;
    }
    let rows = value["results"].as_array()?;
    if let [row] = rows.as_slice()
        && ToolOutputSelectorResult::row_status(row) == Some(ToolOutputSelectorStatus::SelectorTooLarge)
    {
        let page = LinePage::read(row, bytes)?;
        return Some(vec![(page.cursor.offset, page.required_end)]);
    }
    let mut omitted = Vec::new();
    let mut previous_end = None;
    let mut delivered_bytes = false;
    // The producer orders by delivered coordinates. An empty window has
    // coordinates even when a preceding omitted window has none.
    let mut ordered = rows.iter().collect::<Vec<_>>();
    ordered.sort_unstable_by_key(|row| row["selector"]["start"].as_u64());
    for row in ordered {
        let selector = &row["selector"];
        let start = selector["start"].as_u64()?;
        let end = selector["end"].as_u64()?;
        if selector["kind"] != "bytes"
            || start > end
            || end > bytes
            || previous_end.is_some_and(|previous| start <= previous)
        {
            return None;
        }
        previous_end = Some(end);

        let next = row.get("continuation");
        let status = ToolOutputSelectorResult::row_status(row)?;
        if status == ToolOutputSelectorStatus::AggregateOmitted {
            if row["complete"] != false
                || start == end
                || next != Some(selector)
                || ["canonical_range", "exact_bytes", "text", "data_base64", "value"]
                    .into_iter()
                    .any(|key| row.get(key).is_some())
            {
                return None;
            }
            omitted.push((start, end));
            continue;
        }

        let (_, observed_end) = command_log_byte_range(row, bytes)?;
        delivered_bytes |= observed_end != start;
    }
    (delivered_bytes && !omitted.is_empty()).then_some(omitted)
}

#[derive(Default)]
pub(super) struct DeliveryArtifactCoverage {
    pub(super) sha256: String,
    pub(super) bytes: u64,
    pub(super) source_thread_id: Option<String>,
    pub(super) ranges: Vec<(u64, u64)>,
    // Empty means the whole canonical artifact. Otherwise only these requested
    // selections are required; unrelated source bytes are not an obligation.
    pub(super) required_ranges: Vec<(u64, u64)>,
    // The end byte of a paged line selection isn't known until its last
    // page. Keep the exact cursor instead of scanning ahead or owing the log.
    pub(super) pending_lines: std::collections::BTreeSet<LineCursor>,
}

impl DeliveryArtifactCoverage {
    fn missing_ranges(&self, limit: usize) -> (Vec<(u64, u64)>, bool) {
        let full = [(0, self.bytes)];
        let required = if self.required_ranges.is_empty() {
            &full[..]
        } else {
            self.required_ranges.as_slice()
        };
        let mut covered = self.ranges.iter().copied().peekable();
        let mut missing = Vec::new();
        for &(start, end) in required {
            let mut cursor = start;
            while cursor < end {
                match covered.peek().copied() {
                    Some((_, covered_end)) if covered_end <= cursor => {
                        covered.next();
                    }
                    Some((covered_start, covered_end)) if covered_start <= cursor => {
                        // The same covered range can also span a later requirement.
                        cursor = covered_end;
                    }
                    next => {
                        let gap_end = next.map_or(end, |(start, _)| start.min(end));
                        if missing.len() == limit {
                            return (missing, true);
                        }
                        missing.push((cursor, gap_end));
                        cursor = gap_end;
                    }
                }
            }
        }
        (missing, false)
    }

    pub(super) fn recovered(&self) -> bool {
        self.pending_lines.is_empty() && !self.missing_ranges(0).1
    }

    pub(super) fn record_line(&mut self, page: LinePage, requested: bool) {
        if page.next.is_some() || page.required_end > page.delivered_end {
            let resumed = self.pending_lines.remove(&page.cursor);
            if (requested || resumed) && !self.required_ranges.is_empty() {
                self.add_required_ranges([(page.cursor.offset, page.required_end)]);
                self.pending_lines.extend(page.next);
            }
        }
        if page.delivered_end > page.cursor.offset && !self.pending_lines.is_empty() {
            self.advance_lines(page);
        }
        // Even a zero-line page can name a cursor already covered through EOF.
        self.cover([(page.cursor.offset, page.delivered_end)]);
    }

    fn advance_lines(&mut self, page: LinePage) {
        // Only whole delivered lines advance another cursor. If a later
        // subwindow arrives first, its start bounds the skipped bytes exactly.
        let last = page.next.map_or(page.cursor.end, |next| next.start - 1);
        let mut advanced = Vec::new();
        let mut gaps = Vec::new();
        self.pending_lines.retain(|cursor| {
            if last < cursor.start || page.cursor.start > cursor.end
                || page.cursor.start.cmp(&cursor.start) != page.cursor.offset.cmp(&cursor.offset)
                || page.delivered_end <= cursor.offset
            {
                return true;
            }
            if page.cursor.offset > cursor.offset {
                gaps.push((cursor.offset, page.cursor.offset));
            }
            if last < cursor.end && page.delivered_end < self.bytes {
                advanced.push(LineCursor { start: last + 1, end: cursor.end, offset: page.delivered_end });
            }
            false
        });
        self.pending_lines.extend(advanced);
        if !gaps.is_empty() {
            self.add_required_ranges(gaps);
        }
    }

    fn line_recovery_selector(&self) -> Option<JsonValue> {
        let cursor = self.pending_lines.first()?;
        Some(serde_json::json!({"kind":"lines", "start":cursor.start, "end":cursor.end}))
    }

    pub(super) fn contains_recovery(&self, selectors: &[JsonValue], owner: Option<&str>) -> bool {
        if let [selector] = selectors && selector["kind"] == "lines" {
            return owner == self.source_thread_id.as_deref()
                && self.line_recovery_selector().as_ref() == Some(selector);
        }
        !selectors.is_empty() && selectors.iter().all(|selector| {
            if selector["kind"] != "bytes" {
                return false;
            }
            let Some(start) = selector["start"].as_u64() else { return false };
            let Some(end) = selector["end"].as_u64() else { return false };
            start < end && end <= self.bytes
                && (self.required_ranges.is_empty() || self.required_ranges.iter().any(
                    |&(first, last)| first <= start && end <= last,
                ))
        })
    }

    // Equal owner identity means partial observations can be combined across
    // cells. A whole-artifact requirement dominates any subset.
    pub(super) fn merge_matching(&mut self, other: Self) {
        if other.required_ranges.is_empty() {
            self.required_ranges.clear();
            self.pending_lines.clear();
        } else if !self.required_ranges.is_empty() {
            self.add_required_ranges(other.required_ranges);
            self.pending_lines.extend(other.pending_lines);
        }
        self.cover(other.ranges);
    }

    pub(super) fn add_required_ranges(&mut self, ranges: impl IntoIterator<Item = (u64, u64)>) {
        self.required_ranges.extend(ranges);
        normalize_ranges(&mut self.required_ranges);
    }

    pub(super) fn observe(&mut self, evidence: &JsonValue) {
        if evidence["identity"]["sha256"].as_str() != Some(self.sha256.as_str()) {
            return;
        }
        // Parsed values preserve semantic data, not exact source coverage:
        // duplicate keys, escaping and whitespace may have been discarded.
        let ranges = evidence["identity"]["ranges"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|range| Some((range[0].as_u64()?, range[1].as_u64()?)))
            .collect::<Vec<_>>();
        self.cover(ranges);
    }

    /// Records exact byte ranges already delivered from this artifact.
    pub(super) fn cover(&mut self, ranges: impl IntoIterator<Item = (u64, u64)>) {
        let bytes = self.bytes;
        self.ranges.extend(
            ranges
                .into_iter()
                .filter(|(start, end)| start <= end && *end <= bytes),
        );
        normalize_ranges(&mut self.ranges);
        // A literal suffix through EOF also covers any remaining lines in it.
        if let Some(&(start, end)) = self.ranges.last() && end == bytes {
            self.pending_lines.retain(|cursor| cursor.offset < start);
        }
    }
}

fn normalize_ranges(ranges: &mut Vec<(u64, u64)>) {
    ranges.sort_unstable();
    let mut merged = 0;
    for index in 0..ranges.len() {
        let (start, end) = ranges[index];
        if merged > 0 && start <= ranges[merged - 1].1 {
            let last = &mut ranges[merged - 1];
            last.1 = last.1.max(end);
        } else {
            ranges[merged] = (start, end);
            merged += 1;
        }
    }
    ranges.truncate(merged);
}

pub(super) fn delivery_recovery_refusal<'a>(
    obligations: impl Iterator<Item = (&'a String, &'a DeliveryArtifactCoverage)>,
) -> JsonValue {
    const MAX_RECOVERY_ITEMS: usize = 8;
    const MAX_RECOVERY_RANGES: usize = 8;
    let mut pending: Vec<(&String, &DeliveryArtifactCoverage)> = Vec::new();
    let mut count: usize = 0;
    for (id, coverage) in obligations.filter(|(_, coverage)| !coverage.recovered()) {
        count = count.saturating_add(1);
        let index = pending.partition_point(|(other_id, other)| {
            (*other_id, &other.sha256, &other.required_ranges)
                <= (id, &coverage.sha256, &coverage.required_ranges)
        });
        if index < MAX_RECOVERY_ITEMS {
            pending.insert(index, (id, coverage));
            pending.truncate(MAX_RECOVERY_ITEMS);
        }
    }
    let omitted_recovery_count = count.saturating_sub(MAX_RECOVERY_ITEMS);
    let recovery = pending
        .into_iter()
        .take(MAX_RECOVERY_ITEMS)
        .map(|(id, coverage)| {
            // A single line continuation can itself switch to byte recovery.
            // Don't mix it with unrelated windows or spend their budget first.
            let (selectors, more_ranges) = if let Some(selector) = coverage.line_recovery_selector() {
                (vec![selector], coverage.pending_lines.len() > 1 || coverage.missing_ranges(0).1)
            } else {
                let (ranges, more_ranges) = coverage.missing_ranges(MAX_RECOVERY_RANGES);
                let selectors = ranges.into_iter()
                    .map(|(start, end)| serde_json::json!({"kind":"bytes", "start":start, "end":end}))
                    .collect::<Vec<_>>();
                (selectors, more_ranges)
            };
            let mut arguments = serde_json::json!({"artifact_id": id, "selectors": selectors});
            if let Some(owner) = &coverage.source_thread_id {
                arguments["source_thread_id"] = serde_json::json!(owner);
            }
            serde_json::json!({
                "artifact_id": id,
                "canonical_sha256": coverage.sha256,
                "canonical_bytes": coverage.bytes,
                "tool": "read_tool_output",
                "arguments": arguments,
                "more_missing_ranges": more_ranges,
            })
        })
        .collect::<Vec<_>>();
    serde_json::json!({
        "category": super::delivery::DeliveryRefusal::EvidenceRecoveryPending,
        "recovery": recovery,
        "omitted_recovery_count": omitted_recovery_count,
    })
}
