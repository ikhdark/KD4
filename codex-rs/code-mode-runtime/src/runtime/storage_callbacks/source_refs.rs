//! Bounded directory references from retained read recipes, not lookalike script fields.

use std::sync::Arc;

use serde_json::Value;

const MAX_SOURCES: usize = 4;
const MAX_FIELD_BYTES: usize = 512;

// Index while the payload is already decoded at store or recovery. Directory
// pages must not have to parse the retained bodies again.
pub(in crate::runtime) fn source_refs(value: &Value, presentation: &Value) -> Arc<[Value]> {
    let mut refs = Vec::new();
    for record in presentation.as_array().into_iter().flatten() {
        let Some(source) = read_source(value, record) else {
            continue;
        };
        let mut fields = serde_json::Map::new();
        for field in ["path", "source_sha256", "file_revision", "artifact_id"] {
            if let Some(text) = source[field].as_str()
                && !text.is_empty() && text.len() <= MAX_FIELD_BYTES
            {
                fields.insert(field.to_owned(), Value::String(text.to_owned()));
            }
        }
        if !fields.contains_key("path") && !fields.contains_key("artifact_id") {
            continue;
        }
        if let Some(commit) = source["git_source"]["commit_oid"].as_str()
            && commit.len() <= MAX_FIELD_BYTES
        {
            fields.insert("commit_oid".to_owned(), Value::String(commit.to_owned()));
        }
        let reference = Value::Object(fields);
        if !refs.contains(&reference) {
            refs.push(reference);
            if refs.len() == MAX_SOURCES {
                break;
            }
        }
    }
    refs.into()
}

fn read_source<'a>(value: &'a Value, record: &'a Value) -> Option<&'a Value> {
    // A selected row carries the original envelope identity separately.
    if record["fragment"].is_string() {
        return record.get("source");
    }
    let tool = record.get("extractionTool")?;
    if record["nativeOwner"] != true || !tool["namespace"].is_null()
        || !codex_code_mode_protocol::is_read_name(tool["name"].as_str()?)
    {
        return None;
    }
    let mut target = value;
    for segment in record["path"].as_array()? {
        let key = segment.as_str()?;
        target = match target {
            Value::Array(items) => items.get(key.parse::<usize>().ok()?)?,
            Value::Object(fields) => fields.get(key)?,
            _ => return None,
        };
    }
    Some(target)
}
