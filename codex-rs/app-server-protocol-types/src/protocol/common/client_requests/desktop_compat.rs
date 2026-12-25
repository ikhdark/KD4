//! Owns how request fields that KD4 cannot honor are dropped, translated or rejected before decoding.

use crate::protocol::v2;

// Match the desktop's KD4 wire contract even for requests that don't pass
// through Electron. Serde otherwise ignores these fields on start/steer,
// potentially persisting a temporary thread or silently discarding input.
pub(super) fn normalize_desktop_params(
    method: &str,
    params: &mut Option<serde_json::Value>,
) -> serde_json::Result<()> {
    use serde::de::Error as _;
    use serde_json::Value;

    let Some(Value::Object(fields)) = params else {
        return Ok(());
    };
    if matches!(
        method,
        "thread/start" | "thread/resume" | "thread/fork" | "thread/settings/update" | "turn/start"
    ) {
        // KD4 has no sandbox, so legacy sandbox values are meaningless here.
        // Discard them. Do not turn them into a named profile override: that
        // can change project trust or replace a managed selection.
        fields.remove("sandbox");
        fields.remove("sandboxPolicy");
        if fields.remove("approvalsReviewer").is_some_and(|reviewer| {
            !reviewer.is_null() && reviewer != serde_json::json!(v2::ApprovalsReviewer::User)
        }) {
            return Err(serde_json::Error::custom("KD4 supports user approval review only"));
        }
    }
    if matches!(method, "thread/start" | "thread/settings/update" | "turn/start")
        && let Some(value) = fields.remove("disabledPluginIds")
        && !value.is_null() && !value.as_array().is_some_and(Vec::is_empty)
    {
        return Err(serde_json::Error::custom("KD4 cannot enforce per-thread plugin exclusions"));
    }
    if method == "mcpServer/resource/read"
        && ["originCallId", "target", "connectorId"].iter()
            .any(|key| fields.get(*key).is_some_and(|value| !value.is_null()))
    {
        return Err(serde_json::Error::custom("KD4 cannot authenticate scoped MCP resource references"));
    }
    if method == "thread/metadata/update" && fields.get("daybreakEnabled").is_some_and(|value| !value.is_null()) {
        return Err(serde_json::Error::custom("KD4 does not support daybreak metadata"));
    }
    if matches!(method, "turn/start" | "thread/settings/update")
        && let Some(mode) = fields.remove("collaborationMode").filter(|value| !value.is_null())
    {
        if mode["mode"] != serde_json::json!(v2::ModeKind::Default) || !mode["settings"].is_object() {
            return Err(serde_json::Error::custom("KD4 requires default collaboration mode with settings"));
        }
        let settings = &mode["settings"];
        for (flat, nested) in [("model", "model"), ("effort", "reasoning_effort")] {
            if fields.get(flat).is_none_or(Value::is_null) && !settings[nested].is_null() {
                fields.insert(flat.to_owned(), settings[nested].clone());
            }
        }
    }
    match method {
        "thread/start" | "thread/fork" => match fields.remove("ephemeral") {
            None | Some(Value::Null | Value::Bool(false)) => {}
            Some(Value::Bool(true)) => {
                return Err(serde_json::Error::custom(
                    "KD4 cannot create a temporary thread; no persisted thread was created",
                ));
            }
            Some(_) => return Err(serde_json::Error::custom("ephemeral must be a boolean")),
        },
        "turn/start" | "turn/steer" if fields.get("toolOutput").is_some_and(|v| !v.is_null()) => {
            return Err(serde_json::Error::custom(
                "KD4 requires tool output to be sent as text input",
            ));
        }
        _ => {}
    }
    Ok(())
}
