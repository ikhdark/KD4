//! Bounded structural advisories for nested patch results.

use serde_json::Value as JsonValue;

// A cell can print only selected fields of a successful patch. Keep structural
// diagnostics visible even then, without repeating unbounded paths or diffs.
pub(super) fn patch_review_notice(result: &JsonValue) -> Option<String> {
    let diagnostics = result["diagnostics"].as_array()?;
    let mut sample = Vec::new();
    let mut count = 0;
    let mut remaining = 2048;
    for row in diagnostics {
        if !matches!(row["kind"].as_str(), Some("syntax_regression" | "javascript_fragment_syntax" | "conflict_marker")) {
            continue;
        }
        count += 1;
        if sample.len() < 4 {
            let size = row.to_string().len();
            if size <= remaining {
                sample.push(row);
                remaining -= size;
            }
        }
    }
    (count > 0).then(|| serde_json::json!({"patch_review": {
        "operation_id": result["operation_id"],
        "outcome": result["outcome"],
        "advisories": sample,
        "additional": count - sample.len(),
        "notice": "Inspect the affected source and /diagnostics. Recovery lines are 1-based, not necessarily the fault site. Do not replay the write."
    }}).to_string())
}
