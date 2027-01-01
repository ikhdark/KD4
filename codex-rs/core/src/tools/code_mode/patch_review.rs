//! Bounded structural and re-edit advisories for nested patch results.

use serde::Deserialize;
use serde_json::Value as JsonValue;

use crate::tools::handlers::code_graph::CHANGED_DECLARATIONS;
use crate::tools::handlers::code_graph::STALE_USES;
use crate::tools::handlers::code_graph::WITHOUT_USES;
use crate::turn_diff_tracker::ProposedEndpoint;

// A cell can print only selected fields of a successful patch. Keep structural
// diagnostics visible even then, without repeating unbounded paths or diffs.
pub(super) fn patch_review_notice(result: &JsonValue) -> Option<String> {
    let diagnostics = result["diagnostics"].as_array()?;
    let mut sample = Vec::new();
    let mut count = 0;
    let mut remaining = 2048;
    for row in diagnostics {
        let forwarded = match row["kind"].as_str() {
            Some("syntax_regression" | "javascript_fragment_syntax" | "conflict_marker" | STALE_USES) => true,
            Some(CHANGED_DECLARATIONS | WITHOUT_USES) => true,
            Some(crate::tools::source_graph::UNRESOLVED_NAMES) => true,
            Some(crate::tools::handlers::ARCHITECTURE_CHANGE) => true,
            // A bounded scan needs no action; an endpoint that failed its readback does.
            Some(crate::tools::source_path_repair::COVERAGE_INCOMPLETE) => row.get("after_commit").is_some(),
            _ => false,
        };
        if !forwarded {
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
    // The full record stays in /diagnostics of the retained patch result.
    let mut reedits = Vec::new();
    let mut preimages = Vec::new();
    for file in diagnostics.iter().filter(|row| row["kind"] == "reedit_preflight")
        .flat_map(|row| row["files"].as_array().into_iter().flatten())
        .filter(|row| ProposedEndpoint::deserialize(&row["proposed_endpoint"])
            .is_ok_and(ProposedEndpoint::may_be_unintended))
    {
        let row = serde_json::json!({"path": file["path"], "proposed_endpoint": file["proposed_endpoint"]});
        let size = row.to_string().len();
        if size <= remaining {
            if let Some(preimage) = file.get("prepared_preimage") {
                preimages.push((reedits.len(), size, preimage));
            }
            reedits.push(row);
            remaining -= size;
        }
    }
    // Preserve the path/state notices first, then spend only spare bytes on
    // prepared revisions. The full diagnostic remains available separately.
    for (index, size, preimage) in preimages {
        let mut detailed = reedits[index].clone();
        detailed["prepared_preimage"] = preimage.clone();
        let extra = detailed.to_string().len() - size;
        if extra <= remaining {
            reedits[index] = detailed;
            remaining -= extra;
        }
    }
    if count == 0 && reedits.is_empty() {
        return None;
    }
    let mut review = serde_json::json!({
        "operation_id": result["operation_id"],
        "outcome": result["outcome"],
    });
    if count > 0 {
        review["advisories"] = serde_json::json!(sample);
        review["additional"] = (count - sample.len()).into();
    }
    if !reedits.is_empty() {
        review["reedits"] = serde_json::json!(reedits);
    }
    Some(serde_json::json!({"patch_review": review}).to_string())
}
