//! Owns the display layout of directory listings.

use codex_protocol::ToolName;
use serde_json::Value;

use super::evidence_sequence::pack_evidence_sequence;

const UNEXPLORED_SHAPE: &str = "script: unexplored is an array of {path, reason, ...}";
const ENTRIES_SHAPE: &str = "script: entries is an array of {path, kind, ...}";

pub(super) fn is_listing_tool(tool: &ToolName) -> bool {
    // The native inspect_files list operation and its standalone compatibility
    // tool both have plain registered names. An MCP tool can reuse either name.
    tool.namespace.is_none() && matches!(tool.name.as_str(), "list_files" | "inspect_files")
}

/// A whole listing has room for a column header; a partial listing has the
/// same entry format, but still needs all its original coverage diagnostics.
pub(super) fn is_listing(tool: &ToolName, raw: &Value) -> bool {
    is_listing_tool(tool)
        && raw["effective_walk_options"].is_object()
        && raw["path"].is_string()
        && raw["entries"].is_array()
}

/// A depth-limited listing often repeats identical recovery instructions
/// for every sibling. Retain each path and all differing stop metadata.
pub(super) fn compact_listing_cutoffs(raw: &Value) -> Option<Value> {
    let stops = raw["unexplored"].as_array()?;
    let mut table = pack_evidence_sequence(stops)?;
    let shared = take_shared_listing_columns(&mut table, &["path"])?;
    table["shared"] = shared;
    listing_table(&raw["unexplored"], table, UNEXPLORED_SHAPE)
}

pub(super) fn compact_listing_entries(raw: &Value) -> Option<Value> {
    let entries = raw["entries"].as_array()?;
    if !(8..=512).contains(&entries.len()) {
        return None;
    }
    // Use the exact spelling in the response. Never normalize case or slash
    // spelling; a path we cannot reconstruct byte for byte stays unchanged.
    let root = raw["path"].as_str().unwrap_or_default();
    let base = (!root.is_empty()
        && entries.iter().all(|entry| {
            entry["path"]
                .as_str()
                .and_then(|path| path.strip_prefix(root))
                .is_some_and(|suffix| {
                    suffix.starts_with(['/', '\\'])
                        || (!suffix.is_empty() && root.ends_with(['/', '\\']))
                })
        }))
    .then_some(root);
    let mut table = pack_evidence_sequence(entries)?;
    let columns = table["columns"].as_array()?;
    let path_col = columns.iter().position(|col| col == "path")?;
    let metadata_col = columns.iter().position(|col| col == "metadata");
    let rows = table["rows"].as_array_mut()?;
    let metadata = metadata_col
        .map(|col| rows.iter().map(|row| row[col].clone()).collect::<Vec<_>>())
        .and_then(|values| pack_evidence_sequence(&values))
        .and_then(|mut table| {
            let shared = take_shared_listing_columns(&mut table, &[]);
            let columns = table["columns"].as_array()?.clone();
            let rows = table["rows"].as_array()?.clone();
            Some((columns, rows, shared))
        });
    for (index, row) in rows.iter_mut().enumerate() {
        if let Some(suffix) = base.and_then(|base| row[path_col].as_str()?.strip_prefix(base)) {
            row[path_col] = Value::from(suffix);
        }
        if let (Some(col), Some((_, metadata_rows, _))) = (metadata_col, &metadata) {
            row[col] = metadata_rows[index].clone();
        }
    }
    if let Some(base) = base {
        table["path_prefix"] = Value::from(base);
    }
    if let Some((columns, _, shared)) = metadata {
        table["metadata_columns"] = Value::Array(columns);
        if let Some(shared) = shared {
            table["metadata_shared"] = shared;
        }
    }
    if let Some(shared) = take_shared_listing_columns(&mut table, &["path", "metadata"]) {
        table["shared"] = shared;
    }
    listing_table(&raw["entries"], table, ENTRIES_SHAPE)
}

// Label the display before the rows: stored results still expose the original
// array, not the table. Include the label in the existing size comparison.
fn listing_table(raw: &Value, mut table: Value, shape: &str) -> Option<Value> {
    let mut printed = serde_json::json!({"display_only": shape});
    printed.as_object_mut()?.append(table.as_object_mut()?);
    (printed.to_string().len() < raw.to_string().len()).then_some(printed)
}

/// Put common field values in the header; remaining cells still follow the
/// column order. Only called with arrays emitted by pack_evidence_sequence.
fn take_shared_listing_columns(table: &mut Value, keep: &[&str]) -> Option<Value> {
    let columns = table["columns"].as_array()?;
    let rows = table["rows"].as_array()?;
    let first = rows.first()?.as_array()?;
    let common = columns
        .iter()
        .enumerate()
        .filter_map(|(index, name)| {
            let name = name.as_str()?;
            let value = first.get(index)?;
            (!keep.contains(&name) && rows.iter().all(|row| row.get(index) == Some(value)))
                .then(|| (index, name.to_owned(), value.clone()))
        })
        .collect::<Vec<_>>();
    if common.is_empty() {
        return None;
    }
    let columns = table["columns"].as_array_mut()?;
    for (index, _, _) in common.iter().rev() {
        columns.remove(*index);
    }
    for row in table["rows"].as_array_mut()? {
        let cells = row.as_array_mut()?;
        for (index, _, _) in common.iter().rev() {
            cells.remove(*index);
        }
    }
    Some(Value::Object(common.into_iter().map(|(_, key, value)| (key, value)).collect()))
}
