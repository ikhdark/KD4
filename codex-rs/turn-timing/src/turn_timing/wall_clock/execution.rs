//! Execution latency by class, process startup, material progress and delegation.

use std::collections::BTreeMap;

use codex_protocol::protocol::TurnTimingToolCallSource;
use serde_json::Value;
use serde_json::json;

use super::{
    Operations, intersect, length, merged, reasons, status,
};
pub(super) use crate::turn_timing::wall_clock::delegation::delegation;
pub(super) use crate::turn_timing::wall_clock::initialization_burden::initialization_burden;
pub(super) use crate::turn_timing::wall_clock::material_progress::material_progress;

const MAX_CLASS_ROWS: usize = 32;
const MAX_CLASS_NAME_BYTES: usize = 96;

fn class_name(name: &str) -> String {
    use sha2::{Digest, Sha256};
    if name.len() <= MAX_CLASS_NAME_BYTES {
        return format!("tool:{name}");
    }
    // A different namespace prevents collisions with unabridged labels.
    format!("tool-sha256:{}", hex::encode(Sha256::digest(name.as_bytes())))
}

pub(super) fn execution_latency(ops: &Operations<'_>, duration: u64, exclusive: bool) -> Value {
    #[derive(Default)]
    struct Class {
        count: u64,
        total: u64,
        max: u64,
    }
    let mut classes: BTreeMap<String, Class> = BTreeMap::new();
    let mut observe = |name: String, value: u64| {
        let class = classes.entry(name).or_default();
        class.count += 1;
        class.total = class.total.saturating_add(value);
        class.max = class.max.max(value);
    };
    for (_, (start, end)) in &ops.models {
        observe("model_request".to_owned(), end - start);
    }
    for operation in &ops.tools {
        let Some((start, end)) = operation.envelope else {
            continue;
        };
        let value = if exclusive {
            let nested = intersect(&merged(operation.children.clone()), &[(start, end)]);
            (end - start).saturating_sub(length(&nested))
        } else {
            end - start
        };
        observe(format!("tool:{}", operation.call.tool_name), value);
    }
    let mut rows = classes.into_iter().collect::<Vec<_>>();
    rows.sort_by(|a, b| b.1.total.cmp(&a.1.total).then(a.0.cmp(&b.0)));
    let omitted = rows.split_off(rows.len().min(MAX_CLASS_ROWS));
    let other = omitted.iter().fold(Class::default(), |mut other, (_, class)| {
        other.count += class.count;
        other.total = other.total.saturating_add(class.total);
        other.max = other.max.max(class.max);
        other
    });
    let mut rows = rows
        .into_iter()
        .map(|(name, class)| {
            let label = name.strip_prefix("tool:").map(class_name).unwrap_or(name);
            let mut row = json!({"class": label, "count": class.count, "totalNs": class.total, "maxNs": class.max});
            if label.starts_with("tool-sha256:") {
                row["classTruncated"] = json!(true);
            }
            row
        })
        .collect::<Vec<_>>();
    if !omitted.is_empty() {
        rows.push(json!({"class": "other", "classes": omitted.len(), "count": other.count,
            "totalNs": other.total, "maxNs": other.max}));
    }
    let top_level = ops
        .models
        .iter()
        .map(|(_, envelope)| *envelope)
        .chain(
            ops.tools
                .iter()
                .filter(|operation| operation.call.source == TurnTimingToolCallSource::Direct)
                .filter_map(|operation| operation.envelope),
        )
        .collect::<Vec<_>>();
    let covered = length(&merged(top_level));
    let turn = if exclusive { duration.saturating_sub(covered) } else { duration };
    json!({
        "status": status(&ops.gaps),
        "turnNs": turn,
        "classes": rows,
        "gaps": reasons(&ops.gaps),
    })
}
