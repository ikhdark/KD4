//! Recognizing an agent-task read and compacting its capsule.

mod grouped_findings;
mod submission_receipt;

use codex_protocol::ToolName;
use serde_json::Value;

pub(super) use grouped_findings::grouped_findings_without_repeated_evidence;
pub(super) use submission_receipt::compact_submitted_receipt;

const CAPSULE_DISPLAY_ONLY: &str = "script value is the capsule JSON string";

/// The multi-agent task read under any configured non-MCP namespace, under its
/// plain name (no namespace tools), or in its rendered nested-result name.
/// Code Mode's runtime display recipes (code-mode-runtime tool_result_to_v8)
/// see the real ToolName, so they cover the first two; the rendered
/// `<ns>__get_agent_task` form reaches this only from core's projection of
/// displayed nested results (ToolName::plain of the result's tool name).
/// MCP tools keep their own projection.
pub(super) fn is_get_agent_task(tool: &ToolName) -> bool {
    match tool.namespace.as_deref() {
        Some(namespace) => tool.name == "get_agent_task" && !namespace.starts_with("mcp__"),
        None => tool.name == "get_agent_task"
            || tool.name.strip_suffix("__get_agent_task")
                .is_some_and(|namespace| !namespace.is_empty() && !namespace.starts_with("mcp__")),
    }
}

/// A task read prints its assignment and that assignment's immutable capsule.
/// Print a capsule value once when it exactly equals its assignment field; an
/// amended or otherwise differing value stays in both. The capsule's identity,
/// handles, manifest and every other field remain, and scripts keep the raw string.
pub(super) fn task_without_repeated_capsule_values(raw: &Value) -> Option<Value> {
    const SHARED: [(&str, &str); 12] = [
        ("objective", "objective"),
        ("requirements", "acceptance_criteria"),
        ("read_scope", "read_scope"),
        ("write_scope", "write_scope"),
        ("stop_condition", "stop_condition"),
        ("dependencies", "dependencies"),
        ("risk_hints", "risk_hints"),
        ("contract_claims", "contract_claims"),
        ("relation", "relation"),
        ("integration_plan", "integration_plan"),
        ("prohibited_changes", "prohibited_changes"),
        ("required_evidence", "required_evidence"),
    ];
    let assignment = raw.get("task")?.get("assignment")?.as_object()?;
    let text = assignment.get("task_capsule")?.as_str()?;
    let Ok(Value::Object(mut capsule)) = serde_json::from_str::<Value>(text) else {
        return None;
    };
    // Only this assignment's own capsule; anything else prints unchanged.
    if capsule.get("assignment_id").is_none_or(|id| assignment.get("assignment_id") != Some(id)) {
        return None;
    }
    let mut same = serde_json::Map::new();
    for (field, outer) in SHARED {
        if capsule.contains_key(field) && capsule.get(field) == assignment.get(outer) {
            capsule.shift_remove(field);
            same.insert(field.into(), Value::from(outer));
        }
    }
    if same.is_empty() {
        return None;
    }
    let mut projected = raw.clone();
    // Display only: scripts, storage and /task/assignment recovery return the
    // capsule's JSON string, never this object's paths.
    projected["task"]["assignment"]["task_capsule"] = serde_json::json!({
        "display_only": CAPSULE_DISPLAY_ONLY,
        "sha256": hex::encode(<sha2::Sha256 as sha2::Digest>::digest(text.as_bytes())),
        "bytes": text.len(),
        "same_as_assignment": same,
        "remaining_fields": capsule,
    });
    (projected.to_string().len() < raw.to_string().len()).then_some(projected)
}
