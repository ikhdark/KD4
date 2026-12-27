//! Records whether the first request after a restart repeats the one before it.
//!
//! The provider only reuses an unchanged beginning. This is an observation for
//! offline diagnosis: it changes neither the request nor what is retired.

use std::sync::Arc;

use serde_json::Value;
use serde_json::json;

use codex_rollout::RetainedRequest;

use super::super::Session;

const DIAGNOSTIC: &str = "resumed_prompt";

/// These describe one delivery, not the prompt.
const DELIVERY_FIELDS: [&str; 4] =
    ["input", "client_metadata", "prompt_cache_options", "previous_response_id"];

/// Present until this process has sent its first request for a resumed thread.
struct AwaitingFirstRequest;

impl Session {
    pub(in crate::session) fn expect_resumed_prompt(&self) {
        self.services.session_extension_data.insert(AwaitingFirstRequest);
    }

    /// `capture` is the retained evidence of a conversation request. The first
    /// response waits for that evidence to be saved, but not for this: finding
    /// the earlier request reads the whole rollout.
    pub(super) fn record_resumed_prompt(self: &Arc<Self>, attempt: &str, capture: &Value) {
        if self.services.session_extension_data.remove::<AwaitingFirstRequest>().is_none() {
            return;
        }
        let Some(resumed) = capture["logical_request_json"].as_str().map(str::to_owned) else {
            return;
        };
        let (session, attempt) = (Arc::clone(self), attempt.to_owned());
        self.request_capture_tasks.spawn(async move {
            session.compare_with_request_before_restart(&attempt, resumed).await;
        });
    }

    /// A failure here loses the diagnostic and nothing else.
    async fn compare_with_request_before_restart(&self, attempt: &str, resumed: String) {
        let Ok(path) = self.current_rollout_path().await else {
            return;
        };
        let previous = match codex_rollout::last_retained_request(&path, attempt).await {
            Ok(Some(previous)) => previous,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(target: "codex_core::session", %error, "could not read the request before the restart");
                return;
            }
        };
        let compared = tokio::task::spawn_blocking(move || {
            serde_json::from_str(&resumed).ok().map(|resumed: Value| compare(&previous, &resumed))
        }).await;
        if let Ok(Some(mut comparison)) = compared {
            comparison["physical_attempt_id"] = attempt.into();
            self.record_diagnostic(DIAGNOSTIC, comparison).await;
        }
    }
}

fn compare(previous: &RetainedRequest, resumed: &Value) -> Value {
    fn items(request: &Value) -> &[Value] {
        request["input"].as_array().map_or(&[], Vec::as_slice)
    }
    let (held, sent) = (items(&previous.logical_request), items(resumed));
    let repeated = held.iter().zip(sent).take_while(|(held, sent)| held == sent).count();
    let first_difference = held.get(repeated).map(|item| {
        json!({
            "index": repeated,
            "previous": identity(item),
            "resumed": sent.get(repeated).map(identity),
        })
    });
    json!({
        "previous_sampling_request_id": previous.sampling_request_id,
        "previous_physical_attempt_id": previous.physical_attempt_id,
        "history_replaced_since": previous.history_replaced_since,
        "previous_items": held.len(),
        "resumed_items": sent.len(),
        "repeated_items": repeated,
        "first_difference": first_difference,
        "changed_fields": changed_fields(&previous.logical_request, resumed),
    })
}

/// Enough to find the item in both requests. Never its content.
fn identity(item: &Value) -> Value {
    let text = item.to_string();
    json!({
        "type": item["type"],
        "role": item["role"],
        "call_id": item["call_id"],
        "bytes": text.len(),
        "sha256": crate::tool_history::sha256(text.as_bytes()),
    })
}

fn changed_fields(previous: &Value, resumed: &Value) -> Vec<String> {
    let names = [previous, resumed].into_iter()
        .filter_map(Value::as_object)
        .flat_map(|request| request.keys())
        .collect::<std::collections::BTreeSet<_>>();
    names.into_iter()
        .filter(|name| !DELIVERY_FIELDS.contains(&name.as_str()))
        .filter(|name| previous.get(name) != resumed.get(name))
        .cloned()
        .collect()
}
