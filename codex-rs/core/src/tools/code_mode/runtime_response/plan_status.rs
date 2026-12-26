//! Owns the status receipt shown for a plan update the script did not print.

use std::collections::BTreeMap;

use serde_json::Value as JsonValue;

use crate::tools::code_mode::nested_results::bounded_serialized_json;
use crate::tools::code_mode::packet::CodeModePacketReceipt;

pub(super) fn summarize_plan_updates(
    packet: &CodeModePacketReceipt,
    nested_presentations: &mut BTreeMap<usize, (String, bool)>,
) {
    for result in &packet.nested_results {
        if result.failed || !result.output_truncated || result.tool_name != "update_plan" {
            continue;
        }
        let Some(raw) = packet.nested_recovery.get(&result.ordinal)
            .and_then(|entry| entry.pointer("/outcome/result")) else { continue };
        if !raw["revision"].is_string() || !raw["unresolved"].is_array()
            || raw.get("inventory").is_some() || raw.get("remaining_requirements").is_some()
            || raw.get("step_revisions").is_some() || raw.get("tool_failure").is_some()
        {
            continue;
        }
        let mut summary = serde_json::json!({"view":"plan_status"});
        for key in ["revision", "effect", "changed", "step_ids", "unresolved", "completion_authority", "candidate_review", "resolve_skipped"] {
            if let Some(value) = raw.get(key) {
                summary[key] = value.clone();
            }
        }
        if let Some(operations) = raw["obligations"].get("remaining_operations") {
            summary["obligations"]["remaining_operations"] = operations.clone();
        }
        if let Some(pending) = raw.get("pending").and_then(JsonValue::as_object) {
            for (id, row) in pending {
                // Never replace the exact dispatch binding or recovery
                // guidance with a lossy summary marked as complete. If
                // this does not fit, retain the normal directory below.
                summary["pending"][id] = if row["kind"] == serde_json::json!(
                    codex_protocol::plan_tool::pending::Kind::Delegation
                ) {
                    row.clone()
                } else {
                    serde_json::json!({"kind":row["kind"], "next_operation":row["next_operation"]})
                };
            }
        }
        let (text, truncated, _) = bounded_serialized_json(&summary);
        if !truncated {
            nested_presentations.insert(result.ordinal, (text, false));
        }
    }
}
