//! Owns the short list of unfinished work shown first on resume.

use codex_conversation::tool_history::EvidenceAttribution;
use codex_tool_artifacts::ArtifactAccess;
use serde_json::Value;
use serde_json::json;

use crate::unified_exec::process_inventory::ObservationStatus;
use super::ResumeInventoryFilter;
use super::process_records::OperationOutcome;

const UNFILTERED_VIEW: &str =
    "unfiltered view lists only references held by an unfinished operation or live owner, still being written, or with an unconfirmed recorded identity; counts.evidence_references includes every reference";
const OMITTED_ROWS_RECOVERY: &str =
    "Use read_tool_output on this read's retained artifact with the exact JSON pointers above. For remaining rows use structured selectors over /operations, /unresolved_invocations, /current_process_owner or /retained_evidence; do not reconstruct the inventory to page it. Counts include omitted rows. No new control authority is granted.";

pub(super) fn summarize_outstanding(
    filter: Option<&ResumeInventoryFilter>,
    total_operations: usize,
    inventory: &mut Value,
) {
    let operations = inventory["operations"].as_array().into_iter().flatten()
        .enumerate().filter(|(_, record)| filter.is_some() || record["outcome"] != OperationOutcome::DurableTerminalReceipt.as_str())
        .take(32).map(|(index, record)| json!({
            "pointer": format!("/operations/{index}"),
            "call_id": record["call_id"], "session_id": record["session_id"],
            "incarnation": record["incarnation"], "outcome": record["outcome"],
            "owner_verification": record["owner_verification"],
            "parent_cell_id": record["parent_cell_id"],
            "raw_output_artifact_id": record["raw_output_artifact_id"],
            "terminal_receipt": record["terminal_receipt"],
            "current_status": record["current_status"],
            "recorded_status": record["recorded_status"],
        })).collect::<Vec<_>>();
    let invocations = inventory["unresolved_invocations"].as_array().into_iter().flatten()
        .enumerate().take(32).map(|(index, record)| json!({
            "pointer": format!("/unresolved_invocations/{index}"),
            "occurrence": record["occurrence"],
        })).collect::<Vec<_>>();
    let owners = inventory["current_process_owner"].as_array().into_iter().flatten()
        .enumerate().filter(|(_, owner)| owner["status"] != ObservationStatus::Exited.as_str())
        .take(32).map(|(index, owner)| json!({
            "pointer": format!("/current_process_owner/{index}"),
            "session_id": owner["session_id"], "incarnation": owner["incarnation"],
            "status": owner["status"], "shutdown": owner["shutdown"],
            "verified_live": owner["verified_live"],
        })).collect::<Vec<_>>();
    // Outstanding evidence comes from the owners' own state: a reference held
    // by an unfinished operation or live process owner, retention still being
    // written, or a recorded identity that cannot be confirmed. Settled
    // references stay counted and complete at /retained_evidence.
    let held = inventory["operations"].as_array().into_iter().flatten()
        .filter(|record| record["outcome"] != OperationOutcome::DurableTerminalReceipt.as_str())
        .chain(inventory["current_process_owner"].as_array().into_iter().flatten()
            .filter(|owner| owner["status"] != ObservationStatus::Exited.as_str()))
        .filter_map(|record| record["raw_output_artifact_id"].as_str())
        .collect::<std::collections::BTreeSet<_>>();
    // Identity and access only. The recorded obligation repeats fixed
    // coverage text per row (about 560 bytes) and stays at the pointer.
    let evidence = inventory["retained_evidence"].as_array().into_iter().flatten()
        .enumerate().filter(|(_, evidence)| filter.is_some()
            || evidence["access"] == ArtifactAccess::Writing.as_str()
            || evidence["identity_matches_record"] == false
            || (evidence["identity_matches_record"].is_null()
                && evidence["recorded_reference"]["reference_status"] == EvidenceAttribution::Recorded.as_str())
            || evidence["artifact_id"].as_str().is_some_and(|id| held.contains(id)))
        .take(32).map(|(index, evidence)| json!({
            "pointer": format!("/retained_evidence/{index}"),
            "artifact_id": evidence["artifact_id"],
            "access": evidence["access"],
            "reference_status": evidence["recorded_reference"]["reference_status"],
            "identity_matches_record": evidence["identity_matches_record"],
        })).collect::<Vec<_>>();
    inventory["outstanding"] = json!({
        "kind": "resume_state_summary", "version": 1,
        "observed_at": inventory["observed_at"], "counts": inventory["counts"],
        "selection": inventory["selection"], "unfiltered_durable_operations": total_operations,
        "observation": inventory["observation"],
        "rollout_parse_complete": inventory["rollout_parse_complete"],
        "history_complete": inventory["history_complete"],
        "operations": operations, "unresolved_invocations": invocations,
        "retained_evidence": evidence,
        "retained_evidence_selection": UNFILTERED_VIEW,
        "current_process_owner": owners, "limit_per_group": 32,
        "recovery": OMITTED_ROWS_RECOVERY,
    });
    if let Some(call_arguments) = inventory["call_arguments"].as_array() {
        let preview = json!(call_arguments.iter().enumerate().take(8)
            .map(|(index, record)| json!({
                "pointer": format!("/call_arguments/{index}/arguments"),
                "call_id": record["call_id"], "name": record["name"], "occurrence": record["occurrence"],
                "bytes": record["bytes"], "sha256": record["sha256"],
            })).collect::<Vec<_>>());
        inventory["outstanding"]["call_arguments"] = preview;
    }
}

// Normal snapshots still expose all detail at the original pointers. A very
// long ID, error or receipt must not let a small row count swamp /outstanding.
pub(super) fn bound_summary(summary: &mut Value) {
    use crate::tools::context::encoded_size_at_most;
    const LIMIT: usize = 24 * 1024;
    if encoded_size_at_most(summary, LIMIT).is_some() {
        return;
    }
    // Keep a prefix in every group and hash omitted details for repeated
    // status detection. The fixed envelope and seven groups fit even when
    // selection carries long multibyte IDs.
    for group in ["operations", "current_process_owner", "retained_evidence",
        "recent_terminal_operations", "call_arguments", "unresolved_invocations", "work_graph"]
    {
        let Some(value) = summary.get_mut(group) else { continue };
        if encoded_size_at_most(value, 2_560).is_some() {
            continue;
        }
        let digest = crate::tool_history::sha256(value.to_string().as_bytes());
        if let Some(rows) = value.as_array_mut() {
            let mut remaining = 2_560;
            let mut count = 0;
            for row in rows.iter() {
                let Some(bytes) = encoded_size_at_most(row, remaining) else { break };
                remaining = remaining.saturating_sub(bytes + 1);
                count += 1;
            }
            if count == 0 {
                rows[0] = json!({"pointer":rows[0]["pointer"]});
            }
            rows.truncate(count.max(1));
        } else {
            *value = json!({"pointer":"/work_graph"});
        }
        summary["abridged_groups"][group] = digest.into();
    }
}
