//! Project recorded read coverage without opening or refreshing the source.

mod status_page;

use codex_tool_artifacts::ToolOutputSelectorResult;
use codex_tool_artifacts::ToolOutputSelectorStatus;
use serde_json::Value;

pub use status_page::ReadStatusQuery;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvidenceAttribution {
    Recorded,
    Unknown,
}

impl EvidenceAttribution {
    pub(super) fn from_recorded(recorded: bool) -> Self {
        if recorded { Self::Recorded } else { Self::Unknown }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Recorded => "recorded",
            Self::Unknown => "unknown",
        }
    }
}

pub(super) fn selector_succeeded(result: &Value) -> bool {
    ToolOutputSelectorResult::row_status(result) == Some(ToolOutputSelectorStatus::Ok)
}

pub(super) fn selected_parts(value: &Value) -> impl Iterator<Item = &Value> {
    value["results"].as_array().into_iter().flatten()
        .filter(|result| selector_succeeded(result))
        .flat_map(|result| std::iter::once(result).chain(
            result["value"]["hydrated_ranges"].as_array().into_iter().flatten(),
        ))
}

fn merged_byte_ranges(ranges: &mut [(u64, u64)]) -> Vec<(u64, u64)> {
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for &(start, end) in ranges.iter() {
        if let Some(last) = merged.last_mut().filter(|last| start <= last.1) {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

/// Count delivered payloads, including partial search pages; coordinates or
/// retained recovery addresses alone do not establish obtained coverage.
fn collect_obtained_read_ranges(
    value: &serde_json::Value,
    size: u64,
    ranges: &mut Vec<(u64, u64)>,
) {
    for range in value["delivered_ranges"].as_array().into_iter().flatten() {
        if let (Some(start), Some(end)) = (range[0].as_u64(), range[1].as_u64())
            && start <= end
            && end <= size
        {
            ranges.push((start, end));
        }
    }
    for part in selected_parts(value) {
        let range = &part["canonical_range"];
        if let (Some(start), Some(end)) = (range["start"].as_u64(), range["end"].as_u64())
            && start <= end
            && end <= size
            && (part["text"]
                .as_str()
                .is_some_and(|text| text.len() as u64 == end - start)
                || (part["data_base64"].is_string()
                    && part["exact_bytes"].as_u64() == Some(end - start))
                || part["data_hex"].as_str().is_some_and(|hex| {
                    (end - start).checked_mul(2) == Some(hex.len() as u64)
                        && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
                }))
        {
            ranges.push((start, end));
        }
    }
}

/// Bind acquisition to its source revision and resolved selections without
/// retaining payloads. Delivery, retention and whole-file coverage stay distinct;
/// none of these fields certifies semantic examination.
pub fn compact_read_evidence(value: &serde_json::Value) -> serde_json::Value {
    Value::Object(read_evidence_fields(value, ReadEvidenceView::History))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadEvidenceView {
    History,
    Receipt,
}

pub(super) fn read_evidence_fields(value: &Value, view: ReadEvidenceView) -> serde_json::Map<String, Value> {
    let mut pin = serde_json::Map::new();
    for key in [
        "path",
        "environment_id",
        "canonical_uri",
        "source_sha256",
        "canonical_sha256",
        "source_encoding",
        "source_bytes",
        "selector_encoding",
        "selector_coordinate_space",
        "canonical_bytes",
        "git_source",
        "read_mode",
        "file_revision",
        "file_bytes",
        "artifact_id",
        "retained_bytes",
        "retained_artifact_complete",
        "complete",
        "delivered_selection_complete",
        "selection_status",
        "file_complete",
        "selector_bindings",
        "selector_errors",
        "selector_bindings_omitted",
        "selector_errors_omitted",
        "continuation",
        "continuation_stop",
        "range_recovery",
    ] {
        if let Some(value) = value.get(key) {
            pin.insert(key.into(), value.clone());
        }
    }
    let mut ranges = Vec::new();
    collect_obtained_read_ranges(
        value,
        value["canonical_bytes"]
            .as_u64()
            .or_else(|| value["file_bytes"].as_u64())
            .unwrap_or(0),
        &mut ranges,
    );
    let mut merged = merged_byte_ranges(&mut ranges);
    pin.insert(
        "coverage_history_complete".into(),
        serde_json::json!(value["coverage_history_complete"] != false && merged.len() <= 64),
    );
    merged.truncate(64);
    pin.insert("delivered_ranges".into(), serde_json::json!(merged));
    insert_selector_evidence(&mut pin, value, view);
    pin.insert("historical_source".into(), true.into());
    if value["artifact_id"].is_string() {
        pin.insert("recovery_tool".into(), "read_tool_output".into());
    }
    pin
}

pub(super) fn insert_selector_evidence(
    pin: &mut serde_json::Map<String, Value>,
    value: &Value,
    view: ReadEvidenceView,
) {
    if let Some(results) = value["results"].as_array() {
        pin.insert(
            "results".into(),
            results
                .iter()
                .map(|result| {
                    let mut selected = serde_json::Map::new();
                    for key in [
                        "selector",
                        "status",
                        "complete",
                        "canonical_range",
                        "message",
                        "continuation",
                        "child_selectors",
                    ] {
                        if key == "message" && view == ReadEvidenceView::History {
                            continue;
                        }
                        if let Some(detail) = result.get(key) {
                            selected.insert(key.into(), detail.clone());
                        }
                    }
                    serde_json::Value::Object(selected)
                })
                .collect::<Vec<_>>()
                .into(),
        );
    }
}

pub(super) const FORGOTTEN_COVERAGE: &str = "forgotten_coverage";

pub(super) fn recovered_byte_range(selector: &Value) -> Option<(u64, u64)> {
    if selector["kind"] != "bytes" {
        return None;
    }
    let start = selector["start"].as_u64()?;
    let end = selector["end"].as_u64()?;
    (start <= end).then_some((start, end))
}

/// Keep continuous coverage as intervals before bounding the directory. The
/// loss marker records actual eviction; reaching capacity is not eviction.
pub(super) fn merge_recovered_selectors(ranges: &mut Vec<serde_json::Value>, incoming: &[serde_json::Value]) {
    let mut forgotten = false;
    let mut bytes = Vec::new();
    let mut other = Vec::new();
    for selector in ranges.iter().chain(incoming) {
        if selector["kind"] == FORGOTTEN_COVERAGE {
            forgotten = true;
        } else if let Some(range) = recovered_byte_range(selector) {
            bytes.push(range);
        } else if !other.contains(selector) {
            other.push(selector.clone());
        }
    }
    other.extend(
        merged_byte_ranges(&mut bytes)
            .into_iter()
            .map(|(start, end)| serde_json::json!({"kind":"bytes", "start":start, "end":end})),
    );
    forgotten |= other.len() > 64;
    let limit = if forgotten { 63 } else { 64 };
    if other.len() > limit {
        other.drain(..other.len() - limit);
    }
    if forgotten {
        other.push(serde_json::json!({"kind":FORGOTTEN_COVERAGE}));
    }
    *ranges = other;
}
