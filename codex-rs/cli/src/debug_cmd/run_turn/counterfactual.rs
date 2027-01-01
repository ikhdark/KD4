//! Selects one recorded decision to change and describes what the replay actually reached.

use anyhow::Context;
use serde_json::Value;
use serde_json::json;

use super::ToolSource;
use super::source::TurnSource;

const SCOPE: &str = "One refusal was requested. The replay may diverge before reaching it. Recorded replies do not predict later model behavior.";

pub(super) struct Refusal {
    pub(super) call_id: String,
    request: usize,
    reply_item: usize,
    recorded_plan_updates: usize,
}

impl Refusal {
    pub(super) fn select(
        source: &TurnSource,
        tools: ToolSource,
        call_id: String,
    ) -> anyhow::Result<Self> {
        let recording = source
            .recording
            .as_ref()
            .filter(|_| tools == ToolSource::Recorded)
            .context("--refuse-call needs a rollout with recorded tools")?;
        let (request, reply_item, call) =
            locate(source.steps.iter().map(|step| step.items.as_slice()), &call_id)
                .context("--refuse-call must identify one replayable call in the selected turn")?;
        let (output_request, _, output) =
            locate(recording.appended.iter().map(Vec::as_slice), &call_id)
                .context("--refuse-call needs one recorded result for that call")?;
        anyhow::ensure!(
            !call_id.is_empty()
                && request == output_request
                && matches!(
                    (call["type"].as_str(), output["type"].as_str()),
                    (Some("function_call"), Some("function_call_output"))
                        | (Some("custom_tool_call"), Some("custom_tool_call_output"))
                ),
            "--refuse-call needs a function or custom tool call with its own result"
        );
        let recorded_plan_updates = recording.plan_updates.get(&call_id).map_or(0, Vec::len);
        Ok(Self { call_id, request, reply_item, recorded_plan_updates })
    }

    pub(super) fn report(&self, applied: bool) -> Value {
        // Use zero-based positions, not the call's private arguments or run-specific ID.
        json!({
            "decision": "refuse_call",
            "request": self.request,
            "reply_item": self.reply_item,
            "recorded_plan_updates": self.recorded_plan_updates,
            "applied": applied,
            "scope": SCOPE,
        })
    }
}

/// A repeated ID would change multiple answers or pick the wrong recorded result.
fn locate<'a>(
    batches: impl Iterator<Item = &'a [Value]>,
    call_id: &str,
) -> Option<(usize, usize, &'a Value)> {
    let mut found = None;
    for (request, items) in batches.enumerate() {
        for (index, item) in items.iter().enumerate() {
            if item["call_id"].as_str() == Some(call_id) {
                if found.is_some() {
                    return None;
                }
                found = Some((request, index, item));
            }
        }
    }
    found
}
