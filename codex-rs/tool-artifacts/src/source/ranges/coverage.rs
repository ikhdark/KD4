//! Owns the coverage fields of a live range response.

use serde_json::Value;
use serde_json::json;

use crate::ToolOutputSelectorStatus;
use super::ByteEncoding;

// Live text and raw pages share the same exact-coverage rule. Coordinates
// on omitted rows and search matches without a delivered body do not count.
pub(super) fn live_file_complete(output: &Value, size: u64) -> bool {
    // A page of a file that grew ends before the file does.
    if !output["grown_to_bytes"].is_null() {
        return false;
    }
    let rows = output["results"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut delivered = Vec::new();
    let mut include = |row: &Value| {
        if (row["text"].is_string() || row["data_base64"].is_string() || row["data_hex"].is_string())
            && let Some(start) = row["canonical_range"]["start"].as_u64()
            && let Some(end) = row["canonical_range"]["end"].as_u64()
            && start <= end && end <= size
        {
            delivered.push((start, end));
        }
    };
    for row in rows {
        if crate::ToolOutputSelectorResult::row_status(row) != Some(ToolOutputSelectorStatus::Ok) {
            continue;
        }
        include(row);
        if row["selector"]["kind"] == "search"
            && let Some(ranges) = row["value"]["hydrated_ranges"].as_array()
        {
            for range in ranges {
                include(range);
            }
        }
    }
    delivered.sort_unstable();
    super::super::snapshot::covers_file(delivered, size)
}

pub(super) fn update_range_coverage(
    output: &mut Value,
    requested: &[(u64, u64)],
    size: u64,
    encoding: Option<ByteEncoding>,
) -> Option<()> {
    let results = output["results"].as_array()?;
    let mut pending = results.iter().filter_map(|row| row.get("continuation").cloned())
        .collect::<Vec<_>>();
    pending.extend(requested[results.len()..].iter().map(|&(start, end)| {
        json!({"kind":"bytes", "start":start, "end":end})
    }));

    let file_complete = live_file_complete(output, size);
    let complete = pending.is_empty();
    output["complete"] = json!(complete);
    output["delivered_selection_complete"] = json!(complete);
    output["selection_status"] = json!(crate::selector::selection_status_from_outcomes(complete, true, complete));
    output["file_complete"] = json!(file_complete);
    set_recovery(output, pending, encoding);
    Some(())
}

// A live cursor always carries the exact revision of the opened source.
// Empty selector lists must never turn into default whole-file previews.
pub(super) fn set_recovery(output: &mut Value, pending: Vec<Value>, encoding: Option<ByteEncoding>) {
    if !pending.is_empty() {
        let mut arguments = json!({
            "path":output["path"],
            "if_file_revision":output["file_revision"], "selectors":pending,
        });
        if let Some(encoding) = encoding {
            arguments["encoding"] = json!(encoding);
        }
        output["range_recovery"] = json!({"tool":"read_file", "arguments":arguments});
    } else if let Some(fields) = output.as_object_mut() {
        fields.remove("range_recovery");
    }
}
