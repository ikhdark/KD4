//! Owns the display layout of search matches inside a read result.

use serde_json::Value;

use super::super::pack_evidence_sequence;

/// Coordinates repeat the same field names for each hit. Keep all positions,
/// totals, coverage, hydrated ranges and the original continuation recipe.
pub(super) fn compact_printed_search_matches(printed: &mut serde_json::Map<String, Value>) {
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

/// Search coordinates and hydrated evidence remain inline. Only omit aliases
/// derivable from that same result, never a recovery path for missing context.
pub(super) fn project_search_metadata(result: &mut serde_json::Map<String, Value>) {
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
