//! Observe exact attempt identities for unresolved plan routes; never settles dispatches.

use crate::plan_store::PlanDelegationObservations;
use crate::plan_store::PlanLineage;
use crate::session::Session;

impl Session {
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
