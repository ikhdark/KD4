//! Owns the graph of recorded edits shown on resume.

use std::collections::VecDeque;

use codex_protocol::items::TurnItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use serde_json::Value;
use serde_json::json;

use super::super::Session;

const HISTORICAL_ENDPOINTS_MEANING: &str =
    "Historical endpoint indices only, including superseded work. Check live state; no authorization, attribution across gaps or semantic approval.";
const RECORDED_EFFECTS_MEANING: &str =
    "Recent recorded effects in rollout order, not execution order or current source. Null digest means absent. Equal hashes do not establish continuous ownership. Only explicit requirement/validation edges are linked.";

// Reconstruct from native effects, never proposed edits or model summaries.
// Keep only recent endpoints, not a second copy of the rollout's source bodies.
#[derive(Default)]
pub(super) struct WorkGraph {
    patches: VecDeque<Value>,
    omitted: usize,
    uncertain: usize,
}

impl WorkGraph {
    pub(super) fn observe_patch(&mut self, index: usize, item: &RolloutItem) {
        let RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) = item else { return };
        let TurnItem::FileChange(file) = &event.item else { return };
        let Some(effects) = &file.effects else {
            self.uncertain += 1;
            return;
        };
        if !effects.exact {
            self.uncertain += 1;
        }
        let digest = |text: &String| {
            use sha2::Digest;
            hex::encode(sha2::Sha256::digest(text.as_bytes()))
        };
        for (ordinal, edit) in effects.changes.iter().enumerate() {
            if self.patches.len() == 64 {
                self.patches.pop_front();
                self.omitted += 1;
            }
            self.patches.push_back(json!({
                "rollout_item_index": index, "endpoint_index": ordinal,
                "turn_id": event.turn_id, "thread_id": event.thread_id,
                "call_id": file.id, "environment": file.environment,
                "exact_effect_inventory": effects.exact, "path": edit.path,
                "before_sha256": edit.before.as_ref().map(digest),
                "after_sha256": edit.after.as_ref().map(digest),
            }));
        }
    }

    pub(super) async fn project(
        mut self,
        session: &Session,
    ) -> (Value, Value) {
        let mut gaps = Vec::new();
        for index in 0..self.patches.len() {
            let current = &self.patches[index];
            if current["environment"].is_null() {
                continue;
            }
            // An approval owner is process-scoped. Compare recorded bytes
            // across restarts of this thread without transferring ownership.
            let previous = (0..index).rev().find(|&i| {
                let prior = &self.patches[i];
                prior["thread_id"] == current["thread_id"]
                    && prior["path"] == current["path"]
                    && !prior["environment"].is_null()
            });
            if let Some(previous) = previous {
                let matches = self.patches[previous]["after_sha256"] == current["before_sha256"];
                if !matches {
                    gaps.push(index);
                }
                self.patches[index]["previous_endpoint"] = json!(previous);
                self.patches[index]["recorded_preimage_matches"] = json!(matches);
            }
        }
        let mut summary = json!({
            "pointer": "/work_graph", "recent_endpoints": self.patches.len(),
            "omitted_endpoints": self.omitted, "uncertain_publications": self.uncertain,
            "preimage_gaps": gaps, "plan": null,
            "scope": HISTORICAL_ENDPOINTS_MEANING
        });
        let mut graph = json!({
            "endpoints": self.patches, "preimage_gaps": gaps, "plan": null,
            "scope": RECORDED_EFFECTS_MEANING
        });
        if let Some(plan) = session.services.plan_store.execution_snapshot().await {
            let open = &plan.obligations.unresolved;
            graph["plan"] = json!({
                "revision": plan.revision,
                "open": open.iter().take(64).map(|id| json!({
                    "id": id, "input": plan.original_input_sources.get(id),
                })).collect::<Vec<_>>(),
            });
            summary["plan"] = json!({
                "revision": plan.revision, "unresolved": open.len(),
                "open_ids": open.iter().take(8).collect::<Vec<_>>(),
            });
        }
        (graph, summary)
    }
}
