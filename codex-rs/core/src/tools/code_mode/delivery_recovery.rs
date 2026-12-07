//! Exact artifact recovery coverage, independent of cell and dispatch ownership.

use serde_json::Value as JsonValue;

/// A bounded command-log page can describe exact debt without completing
/// the selection. An omitted window contributes no delivered bytes.
pub(crate) fn recoverable_command_log_byte_omissions(value: &JsonValue) -> Option<Vec<(u64, u64)>> {
    let bytes = value["canonical_bytes"].as_u64()?;
    let hash = value["canonical_sha256"].as_str()?;
    if value["historical_authenticity"] != "unverified"
        || value["retained_artifact_complete"] != true
        || value["complete"] != false
        || value["delivered_selection_complete"] != false
        || value.get("unavailable_ranges").is_some()
        || value.get("continuation_stop").is_some()
        || !value["artifact_id"].as_str().is_some_and(|id| !id.is_empty())
        || hash.len() != 64
        || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }

    let mut omitted = Vec::new();
    let mut previous_end = None;
    let mut delivered_bytes = false;
    for row in value["results"].as_array()? {
        let selector = &row["selector"];
        let start = selector["start"].as_u64()?;
        let end = selector["end"].as_u64()?;
        // The owner normalizes byte windows and orders disjoint results.
        if selector["kind"] != "bytes"
            || start > end
            || end > bytes
            || previous_end.is_some_and(|previous| start <= previous)
        {
            return None;
        }
        previous_end = Some(end);

        let next = row.get("continuation");
        if row["status"] == "aggregate_omitted" {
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

        let range = &row["canonical_range"];
        let observed_end = range["end"].as_u64()?;
        let count = observed_end.checked_sub(start)?;
        let has_exact_representation = match (row["text"].as_str(), row["data_base64"].as_str()) {
            (Some(text), None) => text.len() as u64 == count,
            (None, Some(encoded)) => encoded.len() as u64 == count.div_ceil(3).checked_mul(4)?,
            _ => false,
        };
        if row["status"] != "ok"
            || range["start"].as_u64() != Some(start)
            || observed_end > end
            || !has_exact_representation
            || row["exact_bytes"].as_u64() != Some(count)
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
        delivered_bytes |= count != 0;
    }
    (delivered_bytes && !omitted.is_empty()).then_some(omitted)
}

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
