//! Presentation only: never change the task store, preflight, canonical
//! recovery, or the JSON objects returned to a script.
use serde_json::Value;

pub(super) fn spawn(mut view: Value) -> Value {
    if view["coverage_id"].is_string() {
        view["coverage"] = serde_json::json!({
            "kind": "delegation_inventory",
            "settlement": "Host reconciles completed criteria and gates. coverage_id is not an update_plan.resolve ID; resolve only fulfilled input pins. Reconcile any remaining inventory separately."
        });
    }
    view
}

pub(super) fn task(mut view: Value) -> Value {
    // Never synthesize an acceptance verdict from the worker's terminal state.
    // Handoffs, bootstrap contexts and historical attempts have different shapes.
    if view.as_object().is_none_or(|fields| fields.len() != 1) {
        return view;
    }
    let Some(task) = view.get_mut("task").and_then(Value::as_object_mut) else {
        return view;
    };
    let Some(id) = task.get("assignment").and_then(|a| a["assignment_id"].as_str()) else {
        return view;
    };
    if !task.get("current_attempt").is_some_and(|attempt| {
        attempt["assignment_id"] == id && attempt["state"].is_string()
    }) || !task.get("gates").is_some_and(Value::is_array)
        || !task.get("workspace_status").is_some_and(Value::is_object)
    {
        return view;
    }
    let mut ordered = serde_json::Map::with_capacity(task.len());
    for key in [
        "current_attempt",
        "gates",
        "workspace_status",
        "criterion_assessments",
        "dependency_blockers",
    ] {
        if let Some(value) = task.shift_remove(key) {
            ordered.insert(key.to_owned(), value);
        }
    }
    ordered.extend(std::mem::take(task));
    *task = ordered;
    view
}
