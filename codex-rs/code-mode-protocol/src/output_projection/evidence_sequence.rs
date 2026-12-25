//! Owns the compact encoding of an evidence sequence.

use serde_json::Value;

/// The two display encodings used by Code Mode's packEvidenceSequence.
/// Callers choose whether to send this projection and account for its framing.
pub fn pack_evidence_sequence(values: &[Value]) -> Option<Value> {
    if !(4..=8192).contains(&values.len()) {
        return None;
    }
    if values.iter().all(Value::is_number) {
        let mut ranges: Vec<[u64; 2]> = Vec::new();
        for value in values {
            let id = value.as_u64()?;
            if id > crate::MAX_JS_SAFE_INTEGER {
                return None;
            }
            if let Some(last) = ranges.last_mut() {
                if id <= last[1] {
                    return None;
                }
                if id == last[1] + 1 {
                    last[1] = id;
                    continue;
                }
            }
            ranges.push([id, id]);
        }
        return Some(serde_json::json!({"ranges": ranges}));
    }
    if values.len() > 512 {
        return None;
    }
    let columns: Vec<_> = values.first()?.as_object()?.keys().collect();
    if !(2..=32).contains(&columns.len()) {
        return None;
    }
    let rows = values.iter().map(|row| {
        let row = row.as_object()?;
        if row.len() != columns.len() {
            return None;
        }
        columns.iter().map(|key| row.get(*key)).collect::<Option<Vec<_>>>()
    }).collect::<Option<Vec<_>>>()?;
    Some(serde_json::json!({"columns":columns,"rows":rows}))
}
