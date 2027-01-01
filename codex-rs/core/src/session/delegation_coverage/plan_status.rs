//! Observe exact attempt identities for unresolved plan routes; never settles dispatches.

use codex_agent_task_store::AgentTaskBinding;
use codex_protocol::plan_tool::INVENTORY_ID_PREFIX;
use serde_json::json;

use crate::plan_store::PlanDelegationObservations;
use crate::plan_store::PlanExecutionSnapshot;
use crate::plan_store::PlanLineage;
use crate::session::Session;

impl Session {
    /// Only a current terminal attempt can point its parent at a live spawn row.
    /// Follow-ups and inherited plans never acquire that route through mail.
    pub(crate) async fn spawn_handback(&self, binding: &AgentTaskBinding) -> Option<serde_json::Value> {
        let coordinator = self.services.agent_control.task_coordinator();
        let root = coordinator.root_session_id()?;
        if root != binding.root_session_id {
            return None;
        }
        let attempts = coordinator.store()?.observe_spawn_attempts(&root, &[binding.assignment_id]).await.ok()?;
        let &(attempt, state) = attempts.get(&binding.assignment_id)?;
        if attempt != binding.attempt_id || !state.is_terminal() {
            return None;
        }
        let plan = self.services.plan_store.execution_snapshot().await?;
        let sender = self.thread_id().to_string();
        let lineage = plan.repair_lineage();
        let (id, _) = lineage.open_spawn_bindings(&sender)
            .find(|(_, spawn)| spawn.assignment_id == binding.assignment_id)?;
        let qualified = format!("{INVENTORY_ID_PREFIX}{id}");
        let mut observed = PlanDelegationObservations::default();
        observed.spawns.insert(id.to_owned(), (attempt, state));
        let rows = lineage.pending_with_delegations(std::slice::from_ref(&qualified), &observed);
        let row = rows.get(&qualified)?;
        Some(json!({
            "expected_revision": plan.revision,
            "id": qualified,
            "attempt_id": attempt,
            "next_operation": row["next_operation"],
            "required_evidence": row["required_evidence"],
            "read_assignment": row["owner_recovery"]["read_assignment"],
        }))
    }

    /// Whether another request could finish nothing that is open: all steps are completed, and each
    /// dispatch that is left can only be reported. The assessment still names them.
    pub(crate) async fn can_only_report(&self, plan: &PlanExecutionSnapshot) -> bool {
        if plan.has_unfinished_steps() {
            return false;
        }
        let observed = self.observe_plan_delegations(plan.repair_lineage(), &plan.obligations.unresolved).await;
        plan.can_only_report(&observed)
    }

    pub(crate) async fn observe_plan_delegations(
        &self,
        lineage: &PlanLineage,
        unresolved: &[String],
    ) -> PlanDelegationObservations {
        let ids = PlanLineage::delegation_ids(unresolved);
        if ids.is_empty() {
            return PlanDelegationObservations::default();
        }
        let coordinator = self.services.agent_control.task_coordinator();
        let (Some(store), Some(root)) = (coordinator.store(), coordinator.root_session_id()) else {
            return PlanDelegationObservations::default();
        };
        let sender = self.thread_id().to_string();
        let bindings: Vec<_> = lineage.open_spawn_bindings(&sender).collect();
        let assignments: Vec<_> = bindings.iter().map(|(_, binding)| binding.assignment_id).collect();
        let (followups, attempts) = tokio::join!(
            store.followup_statuses(&root, &sender, &ids),
            async {
                if assignments.is_empty() {
                    return Ok(Default::default());
                }
                store.observe_spawn_attempts(&root, &assignments).await
            },
        );
        let spawns = match attempts {
            Ok(attempts) => bindings.into_iter().filter_map(|(id, binding)| {
                Some((id.to_owned(), *attempts.get(&binding.assignment_id)?))
            }).collect(),
            Err(error) => {
                tracing::warn!(%error, "spawn status unavailable for plan guidance");
                Default::default()
            }
        };
        if let Err(error) = &followups {
            tracing::warn!(%error, "follow-up status unavailable for plan guidance");
        }
        PlanDelegationObservations { followups: followups.ok(), spawns }
    }
}
