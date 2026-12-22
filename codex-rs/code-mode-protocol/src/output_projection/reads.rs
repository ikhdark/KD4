use codex_protocol::ToolName;
use codex_protocol::artifact::{ClassificationKind, ReadMode, SelectionStatus, ToolOutputSelectorStatus};
use serde_json::Value;

use super::exact_byte_selector_key;
use super::pack_evidence_sequence;
use super::receipts;
use super::structured::compact_structured_row;
use super::unique_indices;
use super::unique_match;

// Project only facts the wire envelope establishes. A successful search
// can carry useful metadata even without a complete selection.
#[derive(PartialEq, Eq)]
enum SelectorDelivery {
    Complete,
    OkWithoutCompletion,
    Unverified,
}

impl SelectorDelivery {
    fn of(row: &Value) -> Self {
        if row["status"] != ToolOutputSelectorStatus::Ok.as_str() {
            Self::Unverified
        } else if row["complete"] == true {
            Self::Complete
        } else {
            Self::OkWithoutCompletion
        }
    }
}

#[derive(PartialEq, Eq)]
enum ReadPresentation {
    LiveBytes,
    UnsupportedBinary,
    MissingFile,
    Other,
}

impl ReadPresentation {
    fn of(raw: &Value) -> Self {
        match raw["read_mode"].as_str().and_then(ReadMode::from_wire) {
            Some(ReadMode::ByteRanges) => Self::LiveBytes,
            Some(ReadMode::UnsupportedText)
                if raw["classification"]["kind"] == ClassificationKind::LikelyBinary.as_str() =>
            {
                Self::UnsupportedBinary
            }
            Some(ReadMode::NotFound) => Self::MissingFile,
            _ => Self::Other,
        }
    }
}

fn omit_delivery_alias(object: &mut serde_json::Map<String, Value>) {
    if object.get("complete").is_some_and(Value::is_boolean)
        && object.get("delivered_selection_complete") == object.get("complete")
    {
        object.shift_remove("delivered_selection_complete");
    }
}

pub(super) fn project_read(
    tool: &ToolName,
    raw: &Value,
    object: &serde_json::Map<String, Value>,
    projected: &mut serde_json::Map<String, Value>,
) {
    if tool.name == "read_file" && raw["snapshot_original_utf8"] == true {
        // Navigation metadata is retained on the native row.
        projected.shift_remove("cwd_relative_path");
    }
    if object.get("source_sha256").is_some_and(Value::is_string)
        && object.get("canonical_sha256") == object.get("source_sha256")
    {
        projected.shift_remove("canonical_sha256");
    }
    let presentation = ReadPresentation::of(raw);
    if tool.name == "read_file" {
        omit_delivery_alias(projected);
    }
    if object.get("artifact_id") == Some(&Value::Null) {
        projected.shift_remove("artifact_id");
    }
    // Explicit live-file byte recipes remain available to scripts. Don't
    // print both those and an exact immutable binary recovery route.
    if tool.name == "read_file"
        && presentation == ReadPresentation::UnsupportedBinary
        && raw["retained_artifact_complete"] == true
        && raw["artifact_id"].is_string()
        && raw["file_bytes"].as_u64().is_some_and(|size| {
            raw["retained_bytes"].as_u64() == Some(size)
                && raw["canonical_bytes"].as_u64() == Some(size)
        })
    {
        projected.shift_remove("binary_recovery");
    }
    // Native results retain source identity for history and scripts.
    // Presentation need not repeat an exactly reconstructible file URI.
    if let (Some(path), Some(uri)) = (
        object.get("path").and_then(Value::as_str),
        object.get("canonical_uri").and_then(Value::as_str),
    ) {
        let path = path.replace('\\', "/");
        let expected = if path.starts_with('/') {
            Some(format!("file://{path}"))
        } else if path.as_bytes().get(1) == Some(&b':')
            && path.as_bytes().get(2) == Some(&b'/')
            && path.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        {
            Some(format!("file:///{path}"))
        } else {
            None
        };
        if expected.as_deref() == Some(uri) {
            projected.shift_remove("canonical_uri");
        }
    }
    if object.get("complete") == Some(&Value::Bool(true))
        && object.get("selection_status").and_then(Value::as_str) == Some(SelectionStatus::Complete.as_str())
    {
        projected.shift_remove("selection_status");
    }
    // Inline-only reads have no recovery handle. Keep failure diagnostics,
    // partial retention and every live artifact's controls explicit.
    if tool.name == "read_file"
        && presentation != ReadPresentation::LiveBytes
        && object.get("artifact_id").is_none_or(Value::is_null)
        && object.get("retained_bytes").and_then(Value::as_u64) == Some(0)
        && object.get("retained_artifact_complete") == Some(&Value::Bool(false))
        && object.get("snapshot_error").is_none_or(Value::is_null)
    {
        projected.shift_remove("retained_bytes");
        projected.shift_remove("retained_artifact_complete");
    }
    // Keep required retention and search fields even when reconstructible:
    // direct tool responses must still satisfy their advertised schema.
    if let Some(results) = projected.get_mut("results").and_then(Value::as_array_mut) {
        for result in results {
            let delivery = SelectorDelivery::of(result);
            let Some(result) = result.as_object_mut() else {
                continue;
            };
            if delivery != SelectorDelivery::Unverified {
                project_search_metadata(result);
            }
            if let (Some(start), Some(end), Some(bytes)) = (
                result
                    .get("canonical_range")
                    .and_then(|range| range["start"].as_u64()),
                result
                    .get("canonical_range")
                    .and_then(|range| range["end"].as_u64()),
                result.get("exact_bytes").and_then(Value::as_u64),
            ) && end.checked_sub(start) == Some(bytes)
            {
                result.shift_remove("exact_bytes");
            }
            // A completed drain no longer needs a traversal plan. Keep its
            // diagnostic message, selector and exact range for provenance.
            if delivery == SelectorDelivery::Complete && !result.contains_key("continuation") {
                result.shift_remove("subdivision_plan");
            }
        }
    }
}

pub(super) fn compact_printed_read(
    tool: &ToolName,
    raw: &Value,
    complete_read: bool,
    object: &mut serde_json::Map<String, Value>,
) {
    if complete_read {
        compact_complete_read(raw, object);
    }
    compact_printed_search_matches(object);
    if complete_read && tool.name == "read_file" {
        compact_original_readback_digest(object);
        receipts::line_coverage(raw, object);
    }
    // Print exact aliases once, without changing native/direct receipts.
    // Only omit an alias when its matching primary field remains visible.
    if tool.name == "read_file"
        && ReadPresentation::of(raw) == ReadPresentation::MissingFile
        && let Some(note) = object.get("delivery_note").and_then(Value::as_str)
        && object.get("results").and_then(|rows| rows[0]["text"].as_str()) == Some(note)
    {
        object.shift_remove("delivery_note");
    }
    if raw["retained_artifact_complete"] == true
        && object.get("canonical_bytes").is_some_and(Value::is_u64)
        && object.get("retained_bytes") == object.get("canonical_bytes")
    {
        object.shift_remove("retained_bytes");
    }
    omit_delivery_alias(object);
    if tool.name == "read_file"
        && let Some(recovery) = object.get_mut("recovery").and_then(Value::as_object_mut)
        && recovery.get("remaining_selectors").is_some_and(Value::is_array)
        && recovery.get("remaining_selectors") == recovery.get("arguments").and_then(|args| args.get("selectors"))
    {
        recovery.insert("remaining_selectors".into(), serde_json::json!({
            "same_as": "recovery.arguments.selectors"
        }));
    }
}

pub(super) fn compact_selector_bindings(raw: &Value, projected: &mut Value) {
    let Some(results) = raw.get("results").and_then(Value::as_array) else {
        return;
    };
    let Some(bindings) = projected.get_mut("selector_bindings").and_then(Value::as_array_mut) else {
        return;
    };
    // Native symbol/enclosing bindings resolve to exact byte selectors.
    // Index all such results (even incomplete ones) so duplicates remain
    // ambiguous. Keep exact matching for any other selector representation.
    let by_range = unique_indices(results.iter().enumerate().filter_map(|(index, result)| {
        exact_byte_selector_key(result.get("selector")?).map(|key| (index, key))
    }));
    // The native tool sorts, merges and normalizes reads; bind by the echoed
    // selector, never the request order. Refuse ambiguous or incomplete
    // matches, even if one of the duplicated results is itself complete.
    for binding in bindings.iter_mut().filter_map(Value::as_object_mut) {
        if binding.contains_key("result_index")
            || binding.get("syntax_error").is_some_and(|value| value != false)
            || !binding.get("selector_index").is_some_and(Value::is_u64)
        {
            continue;
        }
        let Some([selector]) = binding.get("resolved_selectors").and_then(Value::as_array).map(Vec::as_slice) else {
            continue;
        };
        // A one-result whole snapshot can omit its exact byte selector.
        // Keep the binding literal rather than referring to an omitted field.
        if raw["file_complete"] == true
            && results.len() == 1
            && selector["kind"] == "bytes"
            && selector["start"] == 0
            && selector.get("end") == raw.get("canonical_bytes")
        {
            continue;
        }
        let index = if let Some(key) = exact_byte_selector_key(selector) {
            by_range.get(&key).copied().flatten()
        } else {
            unique_match(results.iter().enumerate()
                .filter(|(_, result)| result.get("selector") == Some(selector)))
                .map(|(index, _)| index)
        };
        let Some(index) = index else { continue; };
        let result = &results[index];
        if SelectorDelivery::of(result) != SelectorDelivery::Complete
            || !(result.get("text").is_some_and(Value::is_string)
                || result.get("data_base64").is_some_and(Value::is_string))
        {
            continue;
        }
        binding.shift_remove("resolved_selectors");
        binding.insert("result_index".into(), Value::from(index));
    }
}

/// Coordinates repeat the same field names for each hit. Keep all positions,
/// totals, coverage, hydrated ranges and the original continuation recipe.
fn compact_printed_search_matches(printed: &mut serde_json::Map<String, Value>) {
    let Some(results) = printed.get_mut("results").and_then(Value::as_array_mut) else {
        return;
    };
    for row in results {
        if row["selector"]["kind"] != "search" {
            continue;
        }
        let selector = &row["selector"];
        let body = &row["value"];
        let repeated = ["query", "start_byte", "regex"].map(|key| {
            (key, selector.get(key).is_some_and(|arg| body.get(key) == Some(arg)))
        });
        let Some(value) = row.get_mut("value").and_then(Value::as_object_mut) else {
            continue;
        };
        for (key, same) in repeated {
            if same {
                value.shift_remove(key);
            }
        }
        if let Some(count) = value.get("matches").and_then(Value::as_array).map(Vec::len)
            && value.get("matches_returned").and_then(Value::as_u64) == Some(count as u64)
        {
            value.shift_remove("matches_returned");
        }
        // An authoritative zero remainder already says the complete search
        // is exhausted. Partial counts and pending pages keep both fields.
        if value.get("coverage_complete").is_some_and(|v| v == true)
            && value.get("match_count_complete").is_none_or(|v| v == true)
            && value.get("remaining_match_count").and_then(Value::as_u64) == Some(0)
            && value.get("search_exhausted").is_some_and(|v| v == true)
        {
            value.shift_remove("search_exhausted");
        }
        if let Some(ranges) = value.get_mut("hydrated_ranges").and_then(Value::as_array_mut) {
            for range in ranges.iter_mut().filter_map(Value::as_object_mut) {
                let bytes = range.get("canonical_range").and_then(|range| {
                    range["end"].as_u64()?.checked_sub(range["start"].as_u64()?)
                });
                if bytes.is_some() && range.get("exact_bytes").and_then(Value::as_u64) == bytes {
                    range.shift_remove("exact_bytes");
                }
            }
        }
        let Some(hits) = value.get_mut("matches") else {
            continue;
        };
        let Some(matches) = hits.as_array().filter(|hits| (4..=8192).contains(&hits.len())) else {
            continue;
        };
        // Choose the smallest display without replacing the fallback for
        // search receipts with other row shapes.
        let general = (matches.len() >= 8)
            .then(|| pack_evidence_sequence(matches))
            .flatten();
        let native = (matches.len() <= 512)
            .then(|| compact_search_hit_table(matches))
            .flatten();
        let smallest = [general, native]
            .into_iter()
            .flatten()
            .map(|table| (table.to_string().len(), table))
            .min_by_key(|(bytes, _)| *bytes);
        if let Some((bytes, table)) = smallest
            && bytes < hits.to_string().len()
        {
            *hits = table;
        }
    }
}

/// Search hit coordinates stay exact. An index points into enclosing_items;
/// a null index represents the original absence of that optional field.
fn compact_search_hit_table(hits: &[Value]) -> Option<Value> {
    let mut coordinates = Vec::with_capacity(hits.len());
    let mut enclosing_items = Vec::new();
    let mut indices = std::collections::HashMap::new();
    for hit in hits {
        let fields = hit.as_object()?;
        let line = fields.get("line")?.as_u64()?;
        let end_line = fields.get("end_line")?.as_u64()?;
        let start = fields.get("start_byte")?.as_u64()?;
        let end = fields.get("end_byte")?.as_u64()?;
        let enclosing = fields.get("enclosing_item");
        if fields.len() != 4 + usize::from(enclosing.is_some())
            || line == 0
            || end_line < line
            || end < start
        {
            return None;
        }
        let index = if let Some(enclosing) = enclosing {
            let item = enclosing.as_object()?;
            // Key the full item, not its name; every range and diagnostic
            // must survive even when the same symbol name appears twice.
            Some(*indices.entry(enclosing.to_string()).or_insert_with(|| {
                let index = enclosing_items.len();
                enclosing_items.push(item);
                index
            }))
        } else {
            None
        };
        coordinates.push(([line, end_line, start, end], index));
    }
    let same_line = coordinates.iter().all(|(row, _)| row[0] == row[1]);
    let has_enclosing = !enclosing_items.is_empty();
    // A fixed-width match can carry the byte width once. Derive it from the
    // observed offsets rather than the query, including for regex or Unicode.
    let shared_width = coordinates
        .first()
        .map(|(first, _)| first[3] - first[2])
        .filter(|width| coordinates.iter().all(|(range, _)| range[3] - range[2] == *width));
    if !same_line && !has_enclosing && shared_width.is_none() {
        return None;
    }
    let mut columns = vec!["line"];
    if !same_line {
        columns.push("end_line");
    }
    columns.extend(["start_byte", "end_byte"]);
    if has_enclosing {
        columns.push("enclosing_item_index");
    }
    let rows: Vec<_> = coordinates
        .into_iter()
        .map(|([line, end_line, start, end], index)| {
            let mut row = vec![Value::from(line)];
            if !same_line {
                row.push(Value::from(end_line));
            }
            row.extend([Value::from(start), Value::from(end)]);
            if has_enclosing {
                row.push(index.map_or(Value::Null, Value::from));
            }
            row
        })
        .collect();
    let mut table = serde_json::json!({"columns": columns, "rows": rows});
    if same_line {
        table["end_line_equals_line"] = Value::Bool(true);
    }
    if has_enclosing {
        table["enclosing_items"] = serde_json::json!(enclosing_items);
    }
    if let Some(width) = shared_width
        && let Some(compact) = compact_search_end_offsets(&table, width)
        && compact.to_string().len() < table.to_string().len()
    {
        return Some(compact);
    }
    Some(table)
}

// Keep the established table if the width annotation would cost more.
fn compact_search_end_offsets(table: &Value, width: u64) -> Option<Value> {
    let mut compact = table.clone();
    let columns = compact.get_mut("columns")?.as_array_mut()?;
    let column = columns.iter().position(|name| name == "end_byte")?;
    columns.remove(column);
    for row in compact.get_mut("rows")?.as_array_mut()? {
        let cells = row.as_array_mut()?;
        cells.get(column)?;
        cells.remove(column);
    }
    compact["end_byte_equals_start_byte_plus"] = Value::from(width);
    Some(compact)
}

/// Keep the original-byte readback fact without printing the same digest
/// twice. A raw range with no snapshot digest never takes this path.
fn compact_original_readback_digest(printed: &mut serde_json::Map<String, Value>) {
    if printed.contains_key("readback_sha256_same_as") {
        return;
    }
    let Some(source) = printed.get("source_sha256").and_then(Value::as_str) else {
        return;
    };
    if source.len() == 64
        && source.bytes().all(|byte| byte.is_ascii_hexdigit())
        && printed.get("readback_sha256").and_then(Value::as_str) == Some(source)
    {
        printed.shift_remove("readback_sha256");
        printed.insert("readback_sha256_same_as".into(), Value::from("source_sha256"));
    }
}

pub(super) fn is_complete_read(tool: &ToolName, raw: &Value) -> bool {
    super::is_read_tool(tool)
        && raw["complete"] == true
        && raw.get("tool_failure").is_none()
        && raw["results"].as_array().is_some_and(|rows| {
            !rows.is_empty()
                && rows.iter().all(|row| SelectorDelivery::of(row) == SelectorDelivery::Complete)
        })
}

/// A delivered read prints its content and the identity later edits and recoveries use. Flags
/// that only restate success go, and so do ranges that only restate the selector or the whole
/// source. Scripts keep the native value, and a partial or failed read prints in full.
fn compact_complete_read(raw: &Value, printed: &mut serde_json::Map<String, Value>) {
    printed.shift_remove("complete");
    // Whole-file coverage is independent of selection success and stays explicit.
    if raw["retained_artifact_complete"] == true {
        printed.shift_remove("retained_artifact_complete");
    }
    if raw["environment_id"] == "local" {
        printed.shift_remove("environment_id");
    }
    if raw["file_complete"] == true {
        printed.shift_remove("canonical_bytes");
    }
    // Recovered log text is the evidence here; read_file keeps the hash patches anchor on.
    if raw.get("source_sha256").is_none() {
        printed.shift_remove("canonical_sha256");
    }
    // historical_authenticity stays in both values: "unverified" is a verdict, not
    // restated success, and an omitted field would read as success here.
    let whole_source = raw["file_complete"] == true
        && raw["results"].as_array().is_some_and(|rows| rows.len() == 1);
    let live_bytes = ReadPresentation::of(raw) == ReadPresentation::LiveBytes;
    let Some(rows) = printed.get_mut("results").and_then(Value::as_array_mut) else {
        return;
    };
    for row in rows.iter_mut().filter_map(Value::as_object_mut) {
        row.shift_remove("status");
        row.shift_remove("complete");
        compact_structured_row(row);
        compact_outline_row(row);
        // A complete selection need not cover the file or encode source
        // offsets (for example, a line window). Keep independent coordinates.
        let Some((start, end)) = row.get("selector").and_then(exact_byte_selector_key) else {
            continue;
        };
        let range_is_alias = row.get("canonical_range").and_then(Value::as_object)
            .is_some_and(|range| {
                range.len() == 2 && range.get("start").and_then(Value::as_u64) == Some(start)
                    && range.get("end").and_then(Value::as_u64) == Some(end)
            });
        if range_is_alias {
            row.shift_remove("canonical_range");
        }
        // For the lone whole-file text slice the UTF-8 text itself supplies
        // both offsets. A raw encoded byte read still keeps the byte selector.
        if !live_bytes
            && whole_source && range_is_alias && start == 0
            && raw["canonical_bytes"].as_u64() == Some(end)
            && row.get("text").and_then(Value::as_str)
                .is_some_and(|text| u64::try_from(text.len()).ok() == Some(end))
        {
            row.shift_remove("selector");
        }
    }
}

/// Outline navigation keeps exact section IDs, signatures, source ranges and all
/// parse/test diagnostics. Only exact aliases and negative truncation markers
/// disappear from printing; the native result remains unchanged.
fn compact_outline_row(row: &mut serde_json::Map<String, Value>) {
    let outline = row.get("selector").is_some_and(|selector| {
        selector["kind"] == "section"
            && selector["id"].as_str().is_some_and(|id| {
                id == "outline" || id.starts_with("outline:")
            })
    });
    if !outline {
        return;
    }
    let Some(items) = row.get_mut("value")
        .and_then(|value| value.get_mut("details"))
        .and_then(|details| details.get_mut("items"))
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for item in items.iter_mut().filter_map(Value::as_object_mut) {
        if item.get("name").is_some_and(Value::is_string)
            && item.get("qualified_name") == item.get("name")
        {
            item.shift_remove("qualified_name");
        }
        if item.get("start_line").is_some_and(Value::is_u64)
            && item.get("definition_line") == item.get("start_line")
        {
            item.shift_remove("definition_line");
        }
        for key in ["signature_truncated", "title_truncated"] {
            if item.get(key) == Some(&Value::Bool(false)) {
                item.shift_remove(key);
            }
        }
    }
}

/// Search coordinates and hydrated evidence remain inline. Only omit aliases
/// derivable from that same result, never a recovery path for missing context.
fn project_search_metadata(result: &mut serde_json::Map<String, Value>) {
    if result.get("selector").and_then(|selector| selector["kind"].as_str()) != Some("search")
    {
        return;
    }
    let redundant_children = result
        .get("child_selectors")
        .and_then(Value::as_array)
        .zip(
            result
                .get("value")
                .and_then(|value| value["hydrated_ranges"].as_array()),
        )
        .is_some_and(|(children, ranges)| {
            !children.is_empty()
                && children.len() == ranges.len()
                && children.iter().zip(ranges).all(|(child, range)| {
                    range.get("selector") == Some(child)
                        && (range.get("text").is_some_and(Value::is_string)
                            || range.get("data_base64").is_some_and(Value::is_string))
                })
        });
    if redundant_children {
        result.shift_remove("child_selectors");
    }
}
