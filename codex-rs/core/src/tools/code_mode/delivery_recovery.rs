//! Exact artifact recovery coverage, independent of cell and dispatch ownership.

use serde_json::Value as JsonValue;

#[derive(Default)]
pub(super) struct DeliveryArtifactCoverage {
    pub(super) sha256: String,
    pub(super) bytes: u64,
    pub(super) ranges: Vec<(u64, u64)>,
    // Empty means the whole canonical artifact. Otherwise only these requested
    // selections are required; unrelated source bytes are not an obligation.
    pub(super) required_ranges: Vec<(u64, u64)>,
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
        !self.missing_ranges(0).1
    }

    pub(super) fn contains_byte_recovery(&self, selectors: &[JsonValue]) -> bool {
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
        } else if !self.required_ranges.is_empty() {
            self.add_required_ranges(other.required_ranges);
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
            let (ranges, more_ranges) = coverage.missing_ranges(MAX_RECOVERY_RANGES);
            let selectors = ranges
                .into_iter()
                .map(|(start, end)| serde_json::json!({"kind":"bytes", "start":start, "end":end}))
                .collect::<Vec<_>>();
            serde_json::json!({
                "artifact_id": id,
                "canonical_sha256": coverage.sha256,
                "canonical_bytes": coverage.bytes,
                "tool": "read_tool_output",
                "arguments": {"artifact_id": id, "selectors": selectors},
                "more_missing_ranges": more_ranges,
            })
        })
        .collect::<Vec<_>>();
    serde_json::json!({
        "category": "evidence_recovery_pending",
        "recovery": recovery,
        "omitted_recovery_count": omitted_recovery_count,
    })
}
