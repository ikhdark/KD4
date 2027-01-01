//! Owns the graph of recorded edits shown on resume.

mod observations;

use observations::Observations;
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
    evidence: Observations,
    patches: VecDeque<Value>,
    omitted: usize,
    uncertain: usize,
}

impl WorkGraph {
    pub(super) fn observe(&mut self, index: usize, item: &RolloutItem, session: &Session) {
        self.evidence.observe(index, item, session);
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
            let after = edit.after.as_ref().map(digest);
            if event.thread_id == session.thread_id && effects.exact
                && file.environment.as_ref().is_some_and(|e| e.environment_id == codex_protocol::items::LOCAL_ENVIRONMENT_ID)
                && let Ok(path) = edit.path.to_abs_path()
            {
                self.evidence.edit(index, path.as_path(), after.as_deref());
            }
            self.patches.push_back(json!({
                "rollout_item_index": index, "endpoint_index": ordinal,
                "turn_id": event.turn_id, "thread_id": event.thread_id,
                "call_id": file.id, "environment": file.environment,
                "exact_effect_inventory": effects.exact, "path": edit.path,
                "before_sha256": edit.before.as_ref().map(digest),
                "after_sha256": after,
            }));
        }
    }

    pub(super) async fn project(
        mut self,
        session: &Session,
        turn: &super::super::turn_context::TurnContext,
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
        self.evidence.project(turn, &mut graph, &mut summary);
        if let Some(plan) = session.services.plan_store.execution_snapshot().await {
            let open = &plan.obligations.unresolved;
            let lineage = plan.repair_lineage();
            let selected = &open[..open.len().min(64)];
            let owners = session.observe_plan_delegations(lineage, selected).await;
            let routes = lineage.pending_with_delegations(selected, &owners);
            graph["plan"] = json!({
                "omitted_open": open.len() - selected.len(),
                "completed": plan.completed_requirement_ids.len(),
                "withdrawn": plan.withdrawn_requirement_ids.len(),
                "revision": plan.revision,
                "open": open.iter().take(64).map(|id| json!({
                    "id": id, "input": plan.original_input_sources.get(id),
                    "route": routes.get(id), "proposal": lineage.proposal_source(id),
                })).collect::<Vec<_>>(),
            });
            summary["plan"] = json!({
                "revision": plan.revision, "unresolved": open.len(),
                "open_ids": open.iter().take(8).collect::<Vec<_>>(),
            });
            if let Some(states) = &plan.step_states {
                summary["plan"]["step_states"] = json!(states);
            }
        }
        (graph, summary)
    }
}
