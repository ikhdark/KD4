//! Reduces a typed task row to what a status check needs.

use serde_json::Value;

/// Storage identity, or a copy of agent_path. The list without status_only has them.
const IDENTITY_FIELDS: [&str; 2] = ["workspace_id", "task_name"];
/// Each of these asks for a next step.
const OPEN_FIELDS: [&str; 3] = ["pending_gates", "stale_reason", "next_required_action"];
/// Meaningless once the attempt has its receipt and nothing is open.
const PROGRESS_FIELDS: [&str; 3] = ["last_progress_at", "lease_state", "nudge_sent_at"];

pub(super) fn reduce(row: &mut Value) {
    let Some(fields) = row.as_object_mut() else { return };
    // A null thread says that no worker is bound, which a missing field would hide.
    fields.retain(|name, value| match name.as_str() {
        "bound_thread_id" => value.is_null(),
        name if IDENTITY_FIELDS.contains(&name) => false,
        _ => !value.is_null() && !value.as_array().is_some_and(Vec::is_empty),
    });
    if fields.contains_key("receipt_status") && !OPEN_FIELDS.iter().any(|name| fields.contains_key(*name)) {
        fields.retain(|name, _| !PROGRESS_FIELDS.contains(&name.as_str()));
    }
}