//! Lossless display layouts for native structured reads.
use serde_json::Value;
use std::collections::HashMap;

use super::encoded_json_len;

/// A clean structured page prints its rows and the selector fields that were not defaults.
pub(super) fn compact_structured_row(row: &mut serde_json::Map<String, Value>) {
    let Some(selector) = row.get_mut("selector").and_then(Value::as_object_mut)
        .filter(|selector| selector.get("kind").is_some_and(|kind| kind == "structured"))
    else {
        return;
    };
    let is_empty = |value: &Value| value.as_array().is_some_and(Vec::is_empty);
    selector.retain(|key, value| match key.as_str() {
        "fields" | "filters" => !is_empty(value),
        "pointer" => value != "",
        "malformed_rows" => value != "error",
        "start_row" => value != 1,
        "max_rows" => value != 100,
        _ => true,
    });
    let Some(page) = row
        .get_mut("value")
        .and_then(Value::as_object_mut)
        .filter(|page| page.get("rows").is_some_and(Value::is_array))
    else {
        return;
    };
    let compact_values = page.get("coverage_complete").is_some_and(|value| value == true)
        && page.get("rows_exhausted").is_some_and(Value::is_boolean)
        && page.get("malformed_rows").is_some_and(|value| value == 0)
        && page.get("errors").is_none_or(is_empty);
    let delivered = page["rows"].as_array().map(Vec::len);
    page.retain(|key, value| match key.as_str() {
        "errors" => !is_empty(value),
        "malformed_rows" => value != 0,
        "rows_exhausted" | "coverage_complete" => value != true,
        "rows_scanned" => value.as_u64().map(|scanned| scanned as usize) != delivered,
        _ => true,
    });
    if compact_values {
        compact_clean_structured_page(page);
    }
}

/// A complete selection can still have a continuation. Leave that cursor and
/// exhaustion flag intact along with row identities, missing fields and nulls.
fn compact_clean_structured_page(page: &mut serde_json::Map<String, Value>) {
    if page.get("rows").and_then(Value::as_array).is_some_and(|rows| (8..=256).contains(&rows.len())) {
        // Genuinely sparse rows cannot also meet the uniform-column rule.
        if !pack_sparse_page_values(page) {
            pack_complete_page_columns(page);
            if page.get("value_columns").is_some() {
                pack_shared_page_columns(page);
            }
        }
        pack_page_string_dictionaries(page);
    }
    compact_consecutive_page_rows(page);
}

fn pack_sparse_page_values(page: &mut serde_json::Map<String, Value>) -> bool {
    if page.contains_key("sparse_value_columns") || page.contains_key("value_columns") {
        return false;
    }
    let Some(rows) = page.get_mut("rows").and_then(Value::as_array_mut) else { return false; };
    let mut positions = HashMap::new();
    let mut keys = Vec::new();
    let mut presence_count = None;
    let mut sparse = false;
    let mut literal_bytes = 0usize;
    let mut positional_bytes = 0usize;
    for row in rows.iter() {
        if !row["row"].is_u64() { return false; }
        let Some(values) = row["value"].as_object() else { return false; };
        sparse |= presence_count.replace(values.len()).is_some_and(|n| n != values.len());
        for key in values.keys() {
            if !key.starts_with('/') { return false; }
            let (position, key_bytes) = *positions.entry(key.as_str()).or_insert_with(|| {
                let position = keys.len();
                keys.push(key.as_str());
                (position, encoded_json_len(key))
            });
            if keys.len() > 64 { return false; }
            // Object key + colon versus pair brackets + index + comma.
            // Values, row metadata and the surrounding delimiters are unchanged.
            literal_bytes = literal_bytes.saturating_add(key_bytes.saturating_add(1));
            positional_bytes = positional_bytes.saturating_add(if position < 10 { 4 } else { 5 });
        }
    }
    sparse |= presence_count.is_some_and(|width| width < keys.len());
    let header = "sparse_value_columns";
    if !sparse || keys.len() < 2 || positional_bytes
        .saturating_add(encoded_json_len(&header))
        .saturating_add(encoded_json_len(&keys))
        .saturating_add(2) >= literal_bytes
    {
        return false;
    }

    let keys: Vec<String> = keys.into_iter().map(str::to_owned).collect();
    let positions: HashMap<_, _> = keys.iter().enumerate().map(|(i, key)| (key.as_str(), i)).collect();
    for row in rows.iter_mut().filter_map(Value::as_object_mut) {
        if let Some(Value::Object(values)) = row.shift_remove("value") {
            // Each pair distinguishes a present null from an omitted field.
            let pairs = values.into_iter().map(|(key, value)| {
                Value::Array(vec![Value::from(positions[key.as_str()]), value])
            }).collect();
            row.insert("value".into(), Value::Array(pairs));
        }
    }
    page.insert(header.into(), serde_json::json!(keys));
    true
}

fn pack_shared_page_columns(page: &mut serde_json::Map<String, Value>) {
    if page.contains_key("value_shared_fields") { return; }
    let Some(columns) = page.get("value_columns").and_then(Value::as_array) else { return; };
    let Some(rows) = page.get("rows").and_then(Value::as_array) else { return; };
    let Some(first) = rows.first().and_then(|r| r["value"].as_array()) else { return; };
    if !rows.iter().all(|row| row["value"].as_array().is_some_and(|values| values.len() == columns.len())) {
        return;
    }
    let mut shared = Vec::new();
    let mut key_bytes = 0usize;
    let mut value_bytes = 0usize;
    for (column, key) in columns.iter().enumerate() {
        let Some(field) = key.as_str() else { return; };
        let sample = &first[column];
        if rows.iter().all(|row| row["value"].get(column)
            .is_some_and(|value| exact_shared_value(value, sample))) {
            shared.push((column, field, sample));
            key_bytes = key_bytes.saturating_add(encoded_json_len(key));
            value_bytes = value_bytes.saturating_add(encoded_json_len(sample));
        }
    }
    if shared.is_empty() { return; }
    let commas_removed = shared.len().min(columns.len().saturating_sub(1));
    let removed = key_bytes.saturating_add(commas_removed).saturating_add(
        value_bytes.saturating_add(commas_removed).saturating_mul(rows.len()),
    );
    let header = "value_shared_fields";
    let added = encoded_json_len(&header).saturating_add(3 + 2 * shared.len())
        .saturating_add(key_bytes).saturating_add(value_bytes);
    if added >= removed { return; }

    let mut keep = vec![true; columns.len()];
    let shared = shared.into_iter().map(|(column, field, sample)| {
        keep[column] = false;
        (field.to_owned(), sample.clone())
    }).collect();
    let retain_columns = |values: &mut Vec<Value>| {
        let mut flags = keep.iter();
        values.retain(|_| flags.next() == Some(&true));
    };
    if let Some(columns) = page.get_mut("value_columns").and_then(Value::as_array_mut) {
        retain_columns(columns);
    }
    if let Some(rows) = page.get_mut("rows").and_then(Value::as_array_mut) {
        for values in rows.iter_mut().filter_map(|row| row["value"].as_array_mut()) {
            retain_columns(values);
        }
    }
    page.insert(header.into(), Value::Object(shared));
}

fn exact_shared_value(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => {
            // IEEE equality also equates -0.0 and 0.0: their exact encodings
            // differ and this distinction can be visible to the consumer.
            left == right && left.as_f64().map(f64::to_bits) == right.as_f64().map(f64::to_bits)
        }
        (Value::Array(left), Value::Array(right)) => left.len() == right.len()
            && left.iter().zip(right).all(|(left, right)| exact_shared_value(left, right)),
        (Value::Object(left), Value::Object(right)) => left.len() == right.len()
            && left.iter().zip(right).all(|((key, left), (other, right))| {
                key == other && exact_shared_value(left, right)
            }),
        _ => left == right,
    }
}

fn pack_page_string_dictionaries(page: &mut serde_json::Map<String, Value>) {
    if page.contains_key("value_string_dictionaries") { return; }
    let sparse = page.contains_key("sparse_value_columns");
    let header = if sparse { "sparse_value_columns" } else { "value_columns" };
    let Some(columns) = page.get(header).and_then(Value::as_array) else { return; };
    let Some(rows) = page.get("rows").and_then(Value::as_array) else { return; };

    if columns.len() > 64 { return; }
    // Collect only present cells, retaining their addresses so a sparse field
    // need not occupy the same pair position in each row.
    let mut cells = vec![Vec::new(); columns.len()];
    for (row, entry) in rows.iter().enumerate() {
        let Some(values) = entry["value"].as_array() else { return; };
        for (slot, value) in values.iter().enumerate() {
            let (column, value) = if sparse {
                let Some(index) = value[0].as_u64().and_then(|n| usize::try_from(n).ok()) else { return; };
                (index, &value[1])
            } else {
                (slot, value)
            };
            let Some(target) = cells.get_mut(column) else { return; };
            if !value.is_null() {
                target.push((row, slot, value));
            }
        }
    }
    let mut candidates = Vec::new();
    let mut saved = 0usize;
    for (column, field) in columns.iter().enumerate() {
        let Some(field) = field.as_str() else { return; };
        let Some(strings) = cells[column].iter().map(|(_, _, value)| value.as_str())
            .collect::<Option<Vec<_>>>() else { continue; };
        let mut lookup = HashMap::new();
        let mut dictionary = Vec::new();
        let mut indices = Vec::with_capacity(strings.len());
        for string in strings.iter().copied() {
            indices.push(*lookup.entry(string).or_insert_with(|| {
                let index = dictionary.len();
                dictionary.push(string);
                index
            }));
        }
        if dictionary.len() == strings.len() { continue; }
        let entry_bytes = encoded_json_len(&field).saturating_add(1)
            .saturating_add(encoded_json_len(&dictionary));
        let old_values = encoded_json_len(&strings);
        let new_values = encoded_json_len(&indices);
        let delta = old_values.saturating_sub(new_values.saturating_add(entry_bytes));
        if delta <= 1 { continue; }
        saved = saved.saturating_add(delta);
        let locations = cells[column].iter().map(|&(row, slot, _)| (row, slot)).collect::<Vec<_>>();
        candidates.push((locations, field, dictionary, indices));
    }

    // Page comma + field name + colon + braces + dictionary entry commas.
    let header = "value_string_dictionaries";
    if candidates.is_empty() || saved <= encoded_json_len(&header).saturating_add(3 + candidates.len()) {
        return;
    }
    let candidates: Vec<_> = candidates.into_iter().map(|(locations, field, values, indices)| {
        (locations, field.to_owned(), serde_json::json!(values), indices)
    }).collect();
    let Some(rows) = page.get_mut("rows").and_then(Value::as_array_mut) else { return; };
    let mut dictionaries = serde_json::Map::new();
    for (locations, field, dictionary, indices) in candidates {
        for ((row, slot), index) in locations.into_iter().zip(indices) {
            let target = &mut rows[row]["value"][slot];
            if sparse { target[1] = Value::from(index); } else { *target = Value::from(index); }
        }
        dictionaries.insert(field, dictionary);
    }
    page.insert(header.into(), Value::Object(dictionaries));
}

fn compact_consecutive_page_rows(page: &mut serde_json::Map<String, Value>) {
    if page.contains_key("rows_begin_at") { return; }
    let Some(rows) = page.get_mut("rows").and_then(Value::as_array_mut).filter(|r| r.len() >= 8) else {
        return;
    };
    let Some(first) = rows.first().and_then(|row| row["row"].as_u64()) else { return; };
    if first == 0 || !rows.iter().enumerate().all(|(i, row)| {
        row.is_object()
            && row["row"].as_u64().is_some_and(|number| first.checked_add(i as u64) == Some(number))
    }) {
        return;
    }
    for row in rows.iter_mut().filter_map(Value::as_object_mut) {
        row.shift_remove("row");
    }
    page.insert("rows_begin_at".into(), Value::from(first));
}

/// Use positional values only on uniform exact pages. Do not drop row
/// identities, fields, or sparse/malformed data. Native values are unchanged.
fn pack_complete_page_columns(page: &mut serde_json::Map<String, Value>) {
    if page.contains_key("value_columns") { return; }
    let Some(rows) = page.get_mut("rows").and_then(Value::as_array_mut) else { return; };
    let Some(first) = rows[0].get("value").and_then(Value::as_object) else { return; };
    if !(2..=32).contains(&first.len()) || first.keys().any(|key| !key.starts_with('/')) {
        return;
    }
    let keys: Vec<_> = first.keys().cloned().collect();
    // Delimiters and values are unchanged; only the repeated JSON field
    // names and colons are removed. Charge the one-time array and field label.
    if encoded_json_len(&keys).saturating_sub(1).saturating_mul(rows.len() - 1) < 160
        || !rows.iter().all(|row| row["value"].as_object().is_some_and(|values| {
            values.len() == keys.len() && keys.iter().all(|key| values.contains_key(key))
        }))
    {
        return;
    }
    for row in rows.iter_mut().filter_map(Value::as_object_mut) {
        if let Some(Value::Object(mut values)) = row.shift_remove("value") {
            let values = keys.iter().filter_map(|key| values.shift_remove(key)).collect();
            row.insert("value".into(), Value::Array(values));
        }
    }
    page.insert("value_columns".into(), serde_json::json!(keys));
}
