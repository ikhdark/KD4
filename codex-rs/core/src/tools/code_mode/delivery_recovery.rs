//! Exact artifact recovery coverage, independent of cell and dispatch ownership.

mod command_log_page;

use codex_protocol::ThreadId;
use serde_json::Value as JsonValue;
pub(crate) use command_log_page::recoverable_command_log_byte_omissions;
pub(super) use command_log_page::LineCursor;
pub(super) use command_log_page::LinePage;
pub(super) use command_log_page::command_log_byte_range;
pub(super) use command_log_page::retained_command_log;

#[derive(Default)]
pub(super) struct DeliveryArtifactCoverage {
    pub(super) sha256: String,
    pub(super) bytes: u64,
    pub(super) source_thread_id: Option<ThreadId>,
    pub(super) ranges: Vec<(u64, u64)>,
    // Empty means the whole canonical artifact. Otherwise only these requested
    // selections are required; unrelated source bytes are not an obligation.
    pub(super) required_ranges: Vec<(u64, u64)>,
    // The end byte of a paged line selection isn't known until its last
    // page. Keep the exact cursor instead of scanning ahead or owing the log.
    pub(super) pending_lines: std::collections::BTreeSet<LineCursor>,
}

// An omitted owner and an explicit self ID both select the caller's artifact.
pub(super) fn recovery_source_owner(
    envelope: &JsonValue,
    current_thread: ThreadId,
) -> Option<Option<ThreadId>> {
    match &envelope["source_thread_id"] {
        JsonValue::Null => Some(None),
        JsonValue::String(owner) => ThreadId::from_string(owner)
            .ok()
            .map(|owner| (owner != current_thread).then_some(owner)),
        _ => None,
    }
}

impl DeliveryArtifactCoverage {
    pub(super) fn matches_source(
        &self,
        owner: Option<ThreadId>,
        sha256: &str,
        bytes: u64,
    ) -> bool {
        self.source_thread_id == owner && self.sha256 == sha256 && self.bytes == bytes
    }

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

    pub(super) fn contains_recovery(&self, selectors: &[JsonValue], owner: Option<ThreadId>) -> bool {
        if owner != self.source_thread_id {
            return false;
        }
        if let [selector] = selectors && selector["kind"] == "lines" {
            return self.line_recovery_selector().as_ref() == Some(selector);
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

    pub(super) fn observe(&mut self, evidence: &JsonValue, owner: Option<ThreadId>) {
        if self.source_thread_id != owner
            || evidence["identity"]["sha256"].as_str() != Some(self.sha256.as_str())
        {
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
    let (recovery, omitted_recovery_count) = plan_delivery_recovery(obligations, MAX_RECOVERY_ITEMS);
    serde_json::json!({
        "category": super::delivery::DeliveryRefusal::EvidenceRecoveryPending,
        "recovery": recovery,
        "omitted_recovery_count": omitted_recovery_count,
    })
}

pub(super) fn next_delivery_recovery<'a>(
    obligations: impl Iterator<Item = (&'a String, &'a DeliveryArtifactCoverage)>,
) -> Option<JsonValue> {
    plan_delivery_recovery(obligations, 1).0.into_iter().next()
}

fn plan_delivery_recovery<'a>(
    obligations: impl Iterator<Item = (&'a String, &'a DeliveryArtifactCoverage)>,
    max_items: usize,
) -> (Vec<JsonValue>, usize) {
    const MAX_RECOVERY_RANGES: usize = 8;
    let mut pending: Vec<(&String, &DeliveryArtifactCoverage)> = Vec::new();
    let mut count: usize = 0;
    for (id, coverage) in obligations.filter(|(_, coverage)| !coverage.recovered()) {
        count = count.saturating_add(1);
        let index = pending.partition_point(|(other_id, other)| {
            (*other_id, other.source_thread_id, &other.sha256, &other.required_ranges)
                <= (id, coverage.source_thread_id, &coverage.sha256, &coverage.required_ranges)
        });
        if index < max_items {
            pending.insert(index, (id, coverage));
            pending.truncate(max_items);
        }
    }
    let omitted_recovery_count = count.saturating_sub(max_items);
    let recovery = pending
        .into_iter()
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
    (recovery, omitted_recovery_count)
}
