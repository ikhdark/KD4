use super::DELEGATION_ID_PREFIX;
use super::INVENTORY_ID_PREFIX;
use super::InventoryDisposition;
use super::InventoryItem;
use super::InventoryStatus;
use super::InventoryUpdate;
use super::MAX_DELEGATION_PREDECESSORS;
use super::PlanLineage;
use super::PlanRequirement;
use super::PlanScopeInputs;
use super::PlanStore;
use super::PlanStoreUpdate;
use super::PlanUpdateEffect;
use super::StagedPlanUpdate;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use sha2::Digest;
use sha2::Sha256;
use std::sync::Arc;

impl PlanStore {
    /// A dispatch opens parent-owned coverage; only verified task evidence may settle it.
    pub async fn stage_delegation_coverage(
        &self,
        turn_id: &str,
        call_id: &str,
        inputs: PlanScopeInputs,
        verified_evidence: Option<&str>,
    ) -> Result<(String, Option<StagedPlanUpdate<'_>>), serde_json::Error> {
        let settled = verified_evidence.map(|evidence| (InventoryStatus::Verified, evidence));
        self.stage_delegation(turn_id, call_id, inputs, settled, false, false).await
    }

    /// Resolve existing delegation IDs with the same alias precedence as
    /// inventory reconciliation. Used for pre-marker durable rows.
    pub async fn closing_delegation_ids(&self, update: &InventoryUpdate) -> Vec<String> {
        let current = self.current.lock().await;
        let requirements = &current.lineage.requirements;
        update.dispositions.iter().filter(|row| row.status.closes()).filter_map(|row| {
            let key = PlanLineage::existing_inventory_key(requirements, &row.id).ok()?;
            if !requirements.get(&key).is_some_and(|row| row.inventory.is_some()) {
                return None;
            }
            key.strip_prefix(INVENTORY_ID_PREFIX)
                .filter(|id| id.starts_with(DELEGATION_ID_PREFIX)).map(str::to_owned)
        }).collect()
    }

    pub async fn stage_typed_followup_coverage(
        &self,
        turn_id: &str,
        call_id: &str,
        inputs: PlanScopeInputs,
    ) -> Result<(String, Option<StagedPlanUpdate<'_>>), serde_json::Error> {
        self.stage_delegation(turn_id, call_id, inputs, None, false, true).await
    }

    /// A dispatch that launched no worker, or whose worker the parent withdrew
    /// before it changed anything, delegated nothing. Close the row it opened
    /// so it cannot hold the final answer later.
    pub async fn stage_unlaunched_delegation(
        &self,
        turn_id: &str,
        call_id: &str,
        evidence: &str,
    ) -> Result<(String, Option<StagedPlanUpdate<'_>>), serde_json::Error> {
        let settled = Some((InventoryStatus::NotApplicable, evidence));
        self.stage_delegation(turn_id, call_id, Default::default(), settled, false, false).await
    }

    /// Settle an existing sender row, but never resurrect coverage removed by
    /// a branch change or rollback when late evidence arrives.
    pub async fn stage_delivered_followup(
        &self,
        turn_id: &str,
        call_id: &str,
        evidence: &str,
    ) -> Result<Option<StagedPlanUpdate<'_>>, serde_json::Error> {
        self.stage_delegation(
            turn_id, call_id, Default::default(), Some((InventoryStatus::Verified, evidence)), true, true,
        ).await.map(|(_, staged)| staged)
    }

    async fn stage_delegation(
        &self,
        turn_id: &str,
        call_id: &str,
        inputs: PlanScopeInputs,
        settled: Option<(InventoryStatus, &str)>,
        existing_only: bool,
        native_followup: bool,
    ) -> Result<(String, Option<StagedPlanUpdate<'_>>), serde_json::Error> {
        let dispatch = serde_json::to_vec(&(turn_id, call_id))?;
        let id = format!("{DELEGATION_ID_PREFIX}{}", hex::encode(Sha256::digest(dispatch)));
        let key = format!("{INVENTORY_ID_PREFIX}{id}");
        let current = self.current.lock().await;
        if existing_only && !current.lineage.requirements.contains_key(&key) {
            return Ok((id, None));
        }
        // Resolve authentic request-pin identities without detaching lineage.
        // An already retained pin never reopens or replaces the prior row.
        let missing_pins = inputs.initial_pins.into_iter()
            .filter_map(|pin| Some((pin.text, pin.source?)))
            .filter_map(|(text, source)| match PlanLineage::input_id(&text, &source) {
                Ok(pin_id) if current.lineage.requirements.contains_key(&pin_id) => None,
                Ok(pin_id) => Some(Ok((pin_id, text, source))),
                Err(error) => Some(Err(error)),
            })
            .collect::<Result<Vec<_>, _>>()?;
        if current.durably_published
            && missing_pins.is_empty()
            && current.lineage.requirements.get(&key).is_some_and(|requirement| {
                (!native_followup || requirement.inventory.as_ref().is_some_and(|row| row.native_followup))
                    && (settled.is_none() || PlanLineage::requirement_completed(requirement)
                        || current.lineage.authorized_supersession(&key).is_some() || requirement.inventory.is_none())
            })
        {
            return Ok((id, None));
        }
        let mut next = current.clone();
        // Creating a plan here must not suppress the first-plan anchor for the
        // user's original scope, including parts not assigned to any worker.
        for (pin_id, text, source) in missing_pins {
            Arc::make_mut(&mut next.lineage).retain_identified_input(pin_id, text, source);
        }
        let retired = next.lineage.authorized_supersession(&key).is_some();
        let requirement = Arc::make_mut(&mut next.lineage).requirements.entry(key).or_insert_with(|| PlanRequirement {
            text: format!(
                "Reconcile delegation from call {call_id:?}: the parent still owns unassigned work and any work left by failed, partial, or canceled attempts."
            ),
            status: StepStatus::Pending,
            source: None,
            superseded_reason: None,
            inventory: Some(InventoryItem { native_followup, ..Default::default() }),
        });
        if native_followup && let Some(item) = requirement.inventory.as_mut() {
            item.native_followup = true;
        }
        // A provisional blocked or unverified disposition still leaves this
        // row open. A final export can settle it without rewriting a closed
        // disposition or an accepted supersession.
        if let Some((status, evidence)) = settled
            && !PlanLineage::requirement_completed(requirement)
            && !retired
            && let Some(item) = requirement.inventory.as_mut()
        {
            requirement.superseded_reason = None;
            requirement.status = StepStatus::Completed;
            item.disposition = Some(InventoryDisposition {
                status,
                evidence: evidence.to_string(),
                validation_receipt_id: None,
                worker_proof: None,
            });
        }
        if next.lineage == current.lineage && current.durably_published {
            return Ok((id, None));
        }
        // The dispatching caller is not shown this revision. Keep the one it
        // holds usable for status-only progress instead of refusing that write
        // as stale and spending a model request on the retry.
        if next.lineage != current.lineage && current.plan.is_some() {
            let previous = current.revision().to_string();
            if !next.delegation_predecessors.contains(&previous) {
                if next.delegation_predecessors.len() >= MAX_DELEGATION_PREDECESSORS {
                    // The first predecessor is the revision visible before
                    // this run of hidden updates. Never evict it for another
                    // hidden revision; any non-delegation edit resets the list.
                    next.delegation_predecessors.remove(1);
                }
                next.delegation_predecessors.push(previous);
            }
        }
        let plan = next.plan.get_or_insert_with(|| UpdatePlanArgs {
            explanation: None,
            plan: Vec::new(),
        }).clone();
        next.derived = Default::default();
        if current.plan.is_none() {
            // An implicit first plan is visible structure, not an unchanged checklist.
            next.checklist_observation = std::sync::Arc::new(());
            next.sampling_owner = None;
        }
        next.last_closure = None;
        let update = PlanStoreUpdate {
            current: plan,
            lineage: next.lineage.clone(),
            effect: PlanUpdateEffect::StructuralRevision,
        };
        Ok((id, Some(StagedPlanUpdate::host(current, next, update))))
    }

    /// Stage authentic steering with the existing obligation owner. The caller
    /// appends the input and resulting plan snapshot in the same history batch.
    pub async fn stage_steering(
        &self,
        inputs: PlanScopeInputs,
    ) -> Result<Option<StagedPlanUpdate<'_>>, serde_json::Error> {
        let current = self.current.lock().await;
        // Steering is conversation input, not a request to create a checklist
        // or restart a finished one. A later plan or delegation still anchors
        // all accepted inputs for this turn via PlanScopeInputs::for_turn.
        let Some(plan) = current.plan.as_ref() else {
            return Ok(None);
        };
        if current.lineage.obligation_summary(plan).unresolved.is_empty() {
            return Ok(None);
        }
        let mut next = current.clone();
        for pin in inputs.initial_pins {
            if let Some(source) = pin.source {
                Arc::make_mut(&mut next.lineage).retain_input(pin.text, source)?;
            }
        }
        if next.lineage == current.lineage {
            return Ok(None);
        }
        next.derived = Default::default();
        next.sampling_owner = None;
        next.last_closure = None;
        // Steering is new user scope, not delegation bookkeeping.
        next.checklist_observation = std::sync::Arc::new(());
        // It still only adds input pins: rows, step IDs and step revisions
        // are exactly as the caller read them, and the new pin stays open.
        // Keep the revision the caller holds usable for non-structural
        // updates instead of refusing its next write as stale.
        let previous = current.revision().to_string();
        if !next.delegation_predecessors.contains(&previous) {
            if next.delegation_predecessors.len() >= MAX_DELEGATION_PREDECESSORS {
                next.delegation_predecessors.remove(1);
            }
            next.delegation_predecessors.push(previous);
        }
        let update = PlanStoreUpdate {
            current: plan.clone(),
            lineage: next.lineage.clone(),
            effect: PlanUpdateEffect::StructuralRevision,
        };
        Ok(Some(StagedPlanUpdate::host(current, next, update)))
    }
}
