//! Bounded structural and re-edit advisories for nested patch results.

use serde_json::Value as JsonValue;

// A cell can print only selected fields of a successful patch. Keep structural
// diagnostics visible even then, without repeating unbounded paths or diffs.
pub(super) fn patch_review_notice(result: &JsonValue) -> Option<String> {
    let diagnostics = result["diagnostics"].as_array()?;
    let mut sample = Vec::new();
    let mut count = 0;
    let mut remaining = 2048;
    for row in diagnostics {
        if !matches!(row["kind"].as_str(), Some("syntax_regression" | "javascript_fragment_syntax" | "conflict_marker" | "dependency_coverage_incomplete")) {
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
    // Keep structural evidence first. Sample history by endpoint rather than
    // dropping the entire diagnostic when a multi-file patch exceeds the budget.
    let history = diagnostics.iter().find(|row| row["kind"] == "reedit_preflight");
    if count == 0 && history.is_none() {
        return None;
    }
    let mut review = serde_json::json!({"patch_review": {
        "operation_id": result["operation_id"],
        "outcome": result["outcome"],
        "advisories": sample,
        "additional": count - sample.len(),
    }});
    if count > 0 {
        review["patch_review"]["notice"] = JsonValue::from(
            "Inspect the affected source and /diagnostics. Recovery lines are 1-based, not necessarily the fault site. Do not replay the write."
        );
    }
    if let Some(history) = history {
        let mut files = Vec::new();
        for file in history["files"].as_array().into_iter().flatten() {
            let size = file.to_string().len();
            if size <= remaining {
                files.push(file);
                remaining -= size;
            }
        }
        review["patch_review"]["reedit_preflight"] = serde_json::json!({
            "total": history["total"], "files": files, "recovery": "/diagnostics",
        });
    }
    Some(review.to_string())
}
