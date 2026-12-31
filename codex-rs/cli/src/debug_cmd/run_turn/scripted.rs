//! Hands each model request to the run's own loop, which answers it after the events before it.

use codex_core::ScriptedModel;
use codex_core::ScriptedReply;
use codex_core::ScriptedReplyFuture;
use codex_core::ScriptedRequest;
use codex_protocol::ThreadId;
use codex_protocol::openai_models::ModelInfo;
use serde_json::Value;
use serde_json::json;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use super::source::ModelFacts;
use super::source::Usage;

const RUN_ENDED: &str = "the offline run has ended";
/// Estimate for a reply without recorded or scripted usage.
const BYTES_PER_TOKEN: usize = 4;

pub(super) struct PendingRequest {
    pub(super) thread_id: ThreadId,
    pub(super) body: Value,
    pub(super) reply: oneshot::Sender<ScriptedReply>,
}

#[derive(Debug)]
pub(super) struct QueuedModel(pub(super) mpsc::UnboundedSender<PendingRequest>);

impl ScriptedModel for QueuedModel {
    fn reply(&self, request: ScriptedRequest) -> ScriptedReplyFuture {
        let (reply, answered) = oneshot::channel();
        let ScriptedRequest { thread_id, body } = request;
        let queued = self.0.send(PendingRequest { thread_id, body, reply });
        Box::pin(async move {
            let ended = || ScriptedReply::Refused { message: RUN_ENDED.to_string() };
            if queued.is_err() {
                return ended();
            }
            answered.await.unwrap_or_else(|_| ended())
        })
    }
}

/// A compaction request ends its input with this trigger. It is not a step of the script.
pub(super) fn is_compaction(body: &Value) -> bool {
    body["input"]
        .as_array()
        .is_some_and(|input| input.iter().any(|item| item["type"] == "compaction_trigger"))
}

pub(super) fn compaction_reply(ordinal: usize, body: &Value) -> ScriptedReply {
    ScriptedReply::Response {
        items: vec![json!({
            "type": "compaction",
            "id": format!("cmp_{ordinal}"),
            "encrypted_content": "offline run: no summary was written",
        })],
        usage: estimated_usage(body, &[]).wire(),
    }
}

pub(super) fn estimated_usage(body: &Value, items: &[Value]) -> Usage {
    let tokens = |bytes: usize| i64::try_from(bytes / BYTES_PER_TOKEN).unwrap_or(i64::MAX);
    Usage {
        input_tokens: tokens(body["input"].to_string().len()),
        cached_input_tokens: 0,
        output_tokens: tokens(items.iter().map(|item| item.to_string().len()).sum()),
        reasoning_output_tokens: 0,
    }
}

/// The catalog row of the stand-in model. Capabilities match the models in daily use.
pub(super) fn catalog_entry(facts: &ModelFacts) -> anyhow::Result<ModelInfo> {
    let efforts = ["low", "medium", "high", "xhigh", "max", "persistent"]
        .map(|effort| json!({"effort": effort, "description": effort}));
    Ok(serde_json::from_value(json!({
        "slug": facts.slug,
        "display_name": facts.slug,
        "description": null,
        "default_reasoning_level": "high",
        "supported_reasoning_levels": efforts,
        "visibility": "list",
        "priority": 0,
        "availability_nux": null,
        "upgrade": null,
        "base_instructions": "",
        "model_messages": facts.model_messages,
        "supports_reasoning_summaries": true,
        "supports_reasoning_effort_updates": true,
        "support_verbosity": true,
        "default_verbosity": "low",
        "truncation_policy": {"mode": "tokens", "limit": 10_000},
        "supports_image_detail_original": true,
        "context_window": facts.context_window,
        "max_context_window": facts.context_window,
        "effective_context_window_percent": 95,
        "input_modalities": ["text", "image"],
        "supports_search_tool": true,
        "multi_agent_version": "v2",
    }))?)
}
