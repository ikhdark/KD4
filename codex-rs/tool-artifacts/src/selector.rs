//! Selector wire types, defaults, delivery evidence and response serialization.
pub(super) mod exact;
pub(super) mod line_index;
pub(super) mod pricing;
pub(super) mod ranges;
pub(super) mod search;

use codex_tools::CanonicalByteRange;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use crate::SelectionStatus;
use crate::{
    ARTIFACT_SEARCH_DEFAULT_MAX_RESULTS, ARTIFACT_TAIL_DEFAULT_BYTES, ARTIFACT_TAIL_DEFAULT_LINES,
    structured,
};
use super::read_error::ReadToolOutputError;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolOutputSelector {
    // Each alias is a name that models wrote for this field and that has no other meaning here.
    // With both names present the call is still refused.
    Bytes {
        #[serde(alias = "start_byte")]
        start: u64,
        #[serde(alias = "end_byte")]
        end: u64,
    },
    Lines {
        #[serde(alias = "start_line")]
        start: usize,
        #[serde(alias = "end_line")]
        end: usize,
    },
    Tail {
        #[serde(default = "artifact_tail_default_lines", alias = "count")]
        lines: usize,
        #[serde(default = "artifact_tail_default_bytes")]
        max_bytes: usize,
    },
    Section {
        id: String,
    },
    JsonPointer {
        pointer: String,
    },
    Structured {
        format: structured::Format,
        #[serde(default)]
        fields: Vec<String>,
        #[serde(default)]
        filters: Vec<structured::Filter>,
        #[serde(default = "structured::default_start_row", alias = "start_line")]
        start_row: usize,
        #[serde(default, skip_serializing_if = "Option::is_none", alias = "end_line")]
        end_row: Option<usize>,
        #[serde(default = "structured::default_max_rows", alias = "limit", alias = "max_records")]
        max_rows: usize,
        #[serde(default = "structured::default_malformed_rows")]
        malformed_rows: structured::MalformedRows,
        #[serde(default)]
        pointer: String,
    },
    Search {
        query: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        regex: bool,
        #[serde(default = "artifact_search_default_exact_count", skip_serializing_if = "artifact_search_has_default_count")]
        exact_match_count: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        enclosing: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        case_insensitive: bool,
        #[serde(default)]
        start_byte: u64,
        #[serde(default = "artifact_search_default_max_results")]
        max_results: usize,
        #[serde(default = "artifact_search_default_context_lines")]
        context_lines: usize,
    },
}

impl ToolOutputSelector {
    pub fn is_search(&self) -> bool {
        matches!(self, Self::Search { .. })
    }

    pub fn is_paged(&self) -> bool {
        matches!(self, Self::Search { .. } | Self::Structured { .. })
    }
}

const fn artifact_search_default_exact_count() -> bool {
    true
}

fn artifact_search_has_default_count(exact: &impl PartialEq<bool>) -> bool {
    *exact == artifact_search_default_exact_count()
}

const fn artifact_search_default_max_results() -> usize {
    ARTIFACT_SEARCH_DEFAULT_MAX_RESULTS
}

const fn artifact_tail_default_lines() -> usize {
    ARTIFACT_TAIL_DEFAULT_LINES
}

const fn artifact_tail_default_bytes() -> usize {
    ARTIFACT_TAIL_DEFAULT_BYTES
}

const fn artifact_search_default_context_lines() -> usize {
    codex_command_analysis::shell_output_summary::FOCUS_CONTEXT_LINES
}

pub use codex_protocol::artifact::ToolOutputSelectorStatus;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ByteSubdivisionPlan {
    pub range: CanonicalByteRange,
    pub chunk_bytes: u64,
    pub chunk_count: u64,
    pub selector_kind: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolOutputSelectorResult {
    pub selector: ToolOutputSelector,
    pub status: ToolOutputSelectorStatus,
    pub complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exact_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_range: Option<CanonicalByteRange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subdivision_plan: Option<ByteSubdivisionPlan>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub child_selectors: Vec<ToolOutputSelector>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continuation: Option<ToolOutputSelector>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl ToolOutputSelectorResult {
    pub fn row_status(row: &Value) -> Option<ToolOutputSelectorStatus> {
        row["status"].as_str().and_then(ToolOutputSelectorStatus::from_wire)
    }

    pub fn is_complete_row(row: &Value) -> bool {
        Self::row_status(row) == Some(ToolOutputSelectorStatus::Ok) && row["complete"] == true
    }

    pub(super) fn state(selector: ToolOutputSelector, status: ToolOutputSelectorStatus) -> Self {
        let continuation =
            (status == ToolOutputSelectorStatus::AggregateOmitted).then(|| selector.clone());
        Self {
            selector,
            status,
            complete: false,
            exact_bytes: None,
            canonical_range: None,
            text: None,
            value: None,
            data_base64: None,
            subdivision_plan: None,
            child_selectors: Vec::new(),
            continuation,
            message: None,
        }
    }

    pub(super) fn is_complete(&self) -> bool {
        self.status == ToolOutputSelectorStatus::Ok && self.complete
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct ReadToolOutputResult {
    pub artifact_id: String,
    pub canonical_sha256: String,
    pub canonical_bytes: u64,
    pub retained_bytes: u64,
    // Known complete producer capture, not merely all bytes in the retained log.
    #[serde(default, rename = "retained_artifact_complete")]
    pub capture_complete: bool,
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable_ranges: Vec<CanonicalByteRange>,
    pub results: Vec<ToolOutputSelectorResult>,
}

pub(super) fn selection_status_from_outcomes(
    complete: bool,
    any_success: bool,
    all_complete: bool,
) -> SelectionStatus {
    if !any_success {
        SelectionStatus::Failed
    } else if complete && all_complete {
        SelectionStatus::Complete
    } else {
        SelectionStatus::Partial
    }
}

impl ReadToolOutputResult {
    /// Requested-page delivery, independent of transport and whole-file coverage.
    pub fn selection_outcome(&self) -> SelectionStatus {
        selection_status_from_outcomes(
            self.complete,
            self.results.iter().any(|result| result.status == ToolOutputSelectorStatus::Ok),
            self.complete && self.results.iter().all(ToolOutputSelectorResult::is_complete),
        )
    }

    pub fn selection_status(&self) -> &'static str {
        self.selection_outcome().as_str()
    }

    /// Exact bytes delivered in this response, including hydrated search context.
    /// Coordinates, recovery handles, and shared references alone are not delivery.
    pub fn delivered_ranges(&self) -> Vec<(u64, u64)> {
        self.payload_ranges(false)
    }

    /// Budget semantic values by their lexical source extent without claiming
    /// that their original spelling was delivered. Reconstruction and overlapping
    /// selectors must neither erase nor double-charge represented source bytes.
    pub fn represented_source_bytes(&self) -> u64 {
        self.payload_ranges(true)
            .iter()
            .map(|(start, end)| end - start)
            .sum()
    }

    fn payload_ranges(&self, include_semantic: bool) -> Vec<(u64, u64)> {
        let mut ranges = Vec::new();
        for result in &self.results {
            if result.status != ToolOutputSelectorStatus::Ok {
                continue;
            }
            if let Some(range) = result.canonical_range
                && (result.text.is_some()
                    || result.data_base64.is_some()
                    || (include_semantic && !result.selector.is_search() && result.value.is_some()))
            {
                ranges.push((range.start, range.end));
            }
            if result.selector.is_search()
                && let Some(hydrated) = result
                    .value
                    .as_ref()
                    .and_then(|value| value["hydrated_ranges"].as_array())
            {
                for value in hydrated {
                    if (value["text"].is_string() || value["data_base64"].is_string())
                        && let (Some(start), Some(end)) = (
                            value["canonical_range"]["start"].as_u64(),
                            value["canonical_range"]["end"].as_u64(),
                        )
                        && start <= end
                        && end <= self.canonical_bytes
                    {
                        ranges.push((start, end));
                    }
                }
            }
        }
        ranges::normalize_byte_ranges_with_fit(ranges, |_, _| true)
    }

    /// Evidence describes delivered coverage, never requested or merely retained bytes.
    /// Equivalent line/byte selectors and overlapping ranges have the same identity.
    pub fn delivered_evidence(&self) -> Option<Value> {
        let ranges = self.delivered_ranges();
        let mut values = Vec::new();
        for result in &self.results {
            if result.status != ToolOutputSelectorStatus::Ok {
                continue;
            }
            if result.canonical_range.is_some()
                && (result.text.is_some() || result.data_base64.is_some())
            {
                continue;
            }
            if let Some(value) = &result.value {
                // Search values include the query and scanned coverage, including
                // successful negative searches. JSON selections retain their location.
                if let ToolOutputSelector::Search {
                    query,
                    regex,
                    case_insensitive,
                    start_byte,
                    ..
                } = &result.selector
                {
                    let proof = value.as_object().map_or_else(|| value.clone(), |fields| {
                        Value::Object(fields.iter()
                            .filter(|(key, _)| key.as_str() != "hydrated_ranges")
                            .map(|(key, value)| (key.clone(), value.clone())).collect())
                    });
                    values.push(serde_json::json!({
                        "matching": {"query": query, "regex": regex, "case_insensitive": case_insensitive, "start_byte": start_byte},
                        "value": proof,
                    }));
                } else {
                    values.push(serde_json::json!({
                        "selector": result.selector,
                        "value": value,
                    }));
                }
            }
        }
        if ranges.is_empty() && values.is_empty() {
            return None;
        }
        values.sort_by_cached_key(Value::to_string);
        values.dedup();
        Some(serde_json::json!({
            "sha256": self.canonical_sha256,
            "ranges": ranges,
            "values": values,
        }))
    }
}

impl Serialize for ReadToolOutputResult {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let mut result = serializer.serialize_struct("ReadToolOutputResult", 10)?;
        result.serialize_field("artifact_id", &self.artifact_id)?;
        result.serialize_field("canonical_sha256", &self.canonical_sha256)?;
        result.serialize_field("canonical_bytes", &self.canonical_bytes)?;
        result.serialize_field("retained_bytes", &self.retained_bytes)?;
        // `complete` says that the selection is complete, not the artifact.
        result.serialize_field("complete", &self.complete)?;
        result.serialize_field("selection_status", &self.selection_status())?;
        result.serialize_field("delivered_selection_complete", &self.complete)?;
        result.serialize_field(
            "retained_artifact_complete",
            &(self.capture_complete
                && self.retained_bytes == self.canonical_bytes
                && self.unavailable_ranges.is_empty()),
        )?;
        if !self.unavailable_ranges.is_empty() {
            result.serialize_field("unavailable_ranges", &self.unavailable_ranges)?;
        }
        result.serialize_field("results", &self.results)?;
        result.end()
    }
}

pub(super) const RECOVERY_SELECTION_CANCELLED: &str = "artifact recovery cancelled before selection completed";

pub(super) fn selection_cancelled(cancellation: Option<&CancellationToken>) -> bool {
    cancellation.is_some_and(CancellationToken::is_cancelled)
}

pub(super) fn check_selection_cancelled(cancellation: Option<&CancellationToken>) -> Result<(), ReadToolOutputError> {
    if selection_cancelled(cancellation) {
        return Err(ReadToolOutputError::Io(RECOVERY_SELECTION_CANCELLED.into()));
    }
    Ok(())
}
