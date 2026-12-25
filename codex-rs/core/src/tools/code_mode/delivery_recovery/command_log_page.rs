//! Owns reading the exact bytes delivered by a command-log page.

use codex_tool_artifacts::HistoricalAuthenticity;
use codex_tool_artifacts::ToolOutputSelectorResult;
use codex_tool_artifacts::ToolOutputSelectorStatus;
use serde_json::Value as JsonValue;

/// Only the native retained-log envelope can turn an incomplete page into
/// scoped recovery. Its hash binds pages; it does not authenticate the log.
pub(in crate::tools::code_mode) fn retained_command_log(value: &JsonValue) -> Option<u64> {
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
pub(in crate::tools::code_mode) struct LineCursor {
    pub(super) start: u64,
    pub(super) end: u64,
    pub(super) offset: u64,
}

#[derive(Clone, Copy)]
pub(in crate::tools::code_mode) struct LinePage {
    pub(super) cursor: LineCursor,
    pub(super) delivered_end: u64,
    pub(super) required_end: u64,
    pub(super) next: Option<LineCursor>,
}

impl LinePage {
    pub(in crate::tools::code_mode) fn read(row: &JsonValue, bytes: u64) -> Option<Self> {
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

pub(in crate::tools::code_mode) fn command_log_byte_range(row: &JsonValue, bytes: u64) -> Option<(u64, u64)> {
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
