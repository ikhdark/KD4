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
        turn: &super::super::turn_context::TurnContext,
    ) -> (Value, Value) {
        let mut gaps = Vec::new();
        for index in 0..self.patches.len() {
            let current = &self.patches[index];
            let environment = &current["environment"];
            if environment.is_null() {
                continue;
            }
            // A local approval owner is process-scoped. Compare recorded bytes
            // across restarts of this thread without transferring ownership.
            // Other environments still require the exact original registration.
            let local = environment["environmentId"] == codex_exec_server::LOCAL_ENVIRONMENT_ID;
            let previous = (0..index).rev().find(|&i| {
                let prior = &self.patches[i];
                prior["thread_id"] == current["thread_id"]
                    && prior["path"] == current["path"]
                    && (prior["environment"] == *environment
                        || (local && prior["environment"]["environmentId"] == environment["environmentId"]))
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
        if let Some(mut plan) = session.services.plan_store.execution_snapshot().await {
            super::super::turn_execution::observe_plan_validation(session, turn, &mut plan).await;
            let open = &plan.obligations.unresolved;
            let validations = plan.validation_receipts.iter().take(64).map(|receipt| {
                let id = &receipt.obligation_id;
                json!({
                    "obligation_id": id, "artifact_id": receipt.artifact_id(),
                    "worker_proof": receipt.worker_target(),
                    "evidence_scope": match (receipt.artifact_id(),receipt.worker_target()) {
                        (Some(_), None)=>Some(codex_verification::assurance::EvidenceScope::CheckOnly),
                        (None, Some(_))=>Some(codex_verification::assurance::EvidenceScope::SourceAcquisition),
                        _=>None,
                    },
                    "stale": plan.stale_validation_ids.contains(id),
                    "reason": plan.stale_validation_reasons.get(id),
                })
            }).collect::<Vec<_>>();
            graph["plan"] = json!({
                "revision": plan.revision, "validation_count": plan.validation_receipts.len(),
                "validations": validations,
                "open": open.iter().take(64).map(|id| json!({
                    "id": id, "input": plan.original_input_sources.get(id),
                    "changed_dependency": plan.changed_validation_dependencies.contains(id),
                })).collect::<Vec<_>>(),
            });
            summary["plan"] = json!({
                "revision": plan.revision, "unresolved": open.len(),
                "open_ids": open.iter().take(8).collect::<Vec<_>>(),
                "stale": plan.stale_validation_ids.len(),
                "changed_dependencies": plan.changed_validation_dependencies.iter().take(8).collect::<Vec<_>>(),
            });
        }
        (graph, summary)
    }
}
