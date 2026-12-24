use super::host_pins::HostEdit;
use super::DELEGATION_ID_PREFIX;
use super::INVENTORY_ID_PREFIX;
use super::InventoryDisposition;
use super::InventoryItem;
use super::InventoryStatus;
use super::InventoryUpdate;
use super::PlanLineage;
use super::PlanRequirement;
use super::PlanScopeInputs;
use super::PlanSpawnBinding;
use super::PlanStore;
use super::StagedPlanUpdate;
use codex_protocol::plan_tool::StepStatus;
use sha2::Digest;
use sha2::Sha256;
use std::sync::Arc;

fn delegation_id(turn_id: &str, call_id: &str) -> Result<String, serde_json::Error> {
    let dispatch = serde_json::to_vec(&(turn_id, call_id))?;
    Ok(format!("{DELEGATION_ID_PREFIX}{}", hex::encode(Sha256::digest(dispatch))))
}

enum DispatchOutcome<'a> {
    Open,
    Unlaunched(&'a str),
    Delivered(&'a str),
}

impl PlanLineage {
    fn delegations(&self) -> impl Iterator<Item = (&str, &PlanRequirement)> {
        let prefix = format!("{INVENTORY_ID_PREFIX}{DELEGATION_ID_PREFIX}");
        self.requirements.range(prefix.clone()..)
            .take_while(move |(key, _)| key.starts_with(&prefix))
            .map(|(key, row)| (key.as_str(), row))
    }

    pub fn open_spawn_bindings<'a>(
        &'a self, sender_thread_id: &'a str,
    ) -> impl Iterator<Item = (&'a str, &'a PlanSpawnBinding)> {
        self.delegations().filter_map(move |(key, row)| {
            if Self::requirement_completed(row) || self.authorized_supersession(key).is_some() {
                return None;
            }
            let item = row.inventory.as_ref()?;
            let id = key.strip_prefix(INVENTORY_ID_PREFIX)?;
            let binding = item.spawn.as_ref()?;
            (!item.native_followup && binding.sender_thread_id == sender_thread_id)
                .then_some((id, binding))
        })
    }

    /// Closing a row transfers responsibility, not ownership of its effects.
    /// An unbound dispatch still needs an exact durable follow-up identity.
    pub fn review_delegations<'a>(
        &'a self, prior_tasks: &'a std::collections::BTreeSet<String>,
    ) -> impl Iterator<Item = (&'a str, Option<&'a PlanSpawnBinding>)> {
        self.delegations().filter_map(move |(key, row)| {
            let item = row.inventory.as_ref()?;
            if item.unlaunched || (prior_tasks.contains(key) && Self::requirement_completed(row)) {
                return None;
            }
            Some((key.strip_prefix(INVENTORY_ID_PREFIX)?, item.spawn.as_ref()))
        })
    }
}

impl StagedPlanUpdate<'_> {
    /// Only an actual transition in this stage can take custody from an open spawn.
    pub fn newly_completed_spawns<'a>(
        &'a self, sender_thread_id: &'a str,
    ) -> impl Iterator<Item = &'a PlanSpawnBinding> {
        self.current.lineage.open_spawn_bindings(sender_thread_id).filter_map(|(id, binding)| {
            self.update.lineage.requirements.get(&format!("{INVENTORY_ID_PREFIX}{id}"))
                .is_some_and(PlanLineage::requirement_completed).then_some(binding)
        })
    }
}

impl PlanStore {
    /// Bind before launching the child. A rollback, closed row or different
    /// dispatch owner cannot acquire a new assignment through this operation.
    pub async fn stage_spawn_binding(
        &self,
        binding: PlanSpawnBinding,
    ) -> std::io::Result<StagedPlanUpdate<'_>> {
        let id = delegation_id(&binding.turn_id, &binding.call_id)?;
        let key = format!("{INVENTORY_ID_PREFIX}{id}");
        let current = self.current.lock().await;
        let mut next = current.clone();
        let unavailable = || std::io::Error::other("no unbound open spawn coverage for this dispatch");
        let item = Arc::make_mut(&mut next.lineage).requirements.get_mut(&key)
            .filter(|row| !PlanLineage::requirement_completed(row)
                && current.lineage.authorized_supersession(&key).is_none())
            .and_then(|row| row.inventory.as_mut())
            .filter(|item| !item.native_followup && item.spawn.is_none())
            .ok_or_else(unavailable)?;
        item.spawn = Some(binding);
        StagedPlanUpdate::host(current, next, HostEdit::Delegation { settled: None })
            .ok_or_else(unavailable)
    }

    /// Recover only sender-owned links from the active lineage, never from
    /// rendered task output, a fork's inherited plan or a guessed task name.
    pub async fn open_spawn_bindings(
        &self,
        sender_thread_id: &str,
    ) -> std::collections::BTreeMap<String, PlanSpawnBinding> {
        self.current.lock().await.lineage.open_spawn_bindings(sender_thread_id)
            .map(|(id, binding)| (id.to_owned(), binding.clone())).collect()
    }

    pub async fn stage_completed_spawn(
        &self,
        binding: &PlanSpawnBinding,
        evidence: &str,
    ) -> Result<Option<StagedPlanUpdate<'_>>, serde_json::Error> {
        let (id, staged) = self.stage_delegation_coverage(
            &binding.turn_id, &binding.call_id, Default::default(), Some(evidence),
        ).await?;
        // The lineage can change between initial selection and publication.
        Ok(staged.filter(|update| update.current.lineage.requirements
            .get(&format!("{INVENTORY_ID_PREFIX}{id}"))
            .and_then(|row| row.inventory.as_ref()?.spawn.as_ref()) == Some(binding)))
    }

    /// Distinguish opening a row from retrying its publication. Even a retry
    /// can have a staged edit, e.g. to retain another authenticated input pin.
    pub async fn stage_delegation_dispatch(
        &self,
        turn_id: &str,
        call_id: &str,
        inputs: PlanScopeInputs,
        native_followup: bool,
    ) -> std::io::Result<(String, bool, Option<StagedPlanUpdate<'_>>)> {
        let (id, staged) = if native_followup {
            self.stage_typed_followup_coverage(turn_id, call_id, inputs).await?
        } else {
            self.stage_delegation_coverage(turn_id, call_id, inputs, None).await?
        };
        let key = format!("{INVENTORY_ID_PREFIX}{id}");
        let unchanged;
        let before = match &staged {
            Some(update) => &*update.current,
            None => {
                unchanged = self.current.lock().await;
                &*unchanged
            }
        };
        let prior = before.lineage.requirements.get(&key);
        // Only a follow-up has a durable, exact retry identity. The task store
        // must confirm that binding before even a legacy row can be reused.
        if let Some(row) = prior
            && (!native_followup || row.inventory.as_ref().is_none_or(|item| item.spawn.is_some())
                || PlanLineage::requirement_completed(row)
                || before.lineage.authorized_supersession(&key).is_some())
        {
            return Err(std::io::Error::other("delegation call already owns coverage; no new dispatch was admitted"));
        }
        Ok((id, prior.is_none(), staged))
    }

    /// A dispatch opens parent-owned coverage; only verified task evidence may settle it.
    pub async fn stage_delegation_coverage(
        &self,
        turn_id: &str,
        call_id: &str,
        inputs: PlanScopeInputs,
        verified_evidence: Option<&str>,
    ) -> Result<(String, Option<StagedPlanUpdate<'_>>), serde_json::Error> {
        let outcome = verified_evidence.map_or(DispatchOutcome::Open, DispatchOutcome::Delivered);
        self.stage_delegation(turn_id, call_id, inputs, outcome, false).await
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
        self.stage_delegation(turn_id, call_id, inputs, DispatchOutcome::Open, true).await
    }

    /// Settle only a fresh dispatch that its owner knows never launched.
    pub async fn stage_unlaunched_delegation(
        &self,
        turn_id: &str,
        call_id: &str,
        evidence: &str,
    ) -> Result<(String, Option<StagedPlanUpdate<'_>>), serde_json::Error> {
        // The dispatch owner verified that nothing was delegated. This settles
        // only its coverage row; a model's not_applicable never settles work.
        self.stage_delegation(turn_id, call_id, Default::default(), DispatchOutcome::Unlaunched(evidence), false).await
    }

    /// Non-admission proves nothing about a different owner restored by rollback.
    pub async fn stage_unlaunched_followup(
        &self,
        turn_id: &str,
        call_id: &str,
        evidence: &str,
    ) -> Result<Option<StagedPlanUpdate<'_>>, serde_json::Error> {
        let (id, staged) = self.stage_delegation(
            turn_id, call_id, Default::default(), DispatchOutcome::Unlaunched(evidence), true,
        ).await?;
        Ok(staged.filter(|update| update.current.lineage.requirements
            .get(&format!("{INVENTORY_ID_PREFIX}{id}"))
            .and_then(|row| row.inventory.as_ref())
            .is_some_and(|row| row.native_followup)))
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
            turn_id, call_id, Default::default(), DispatchOutcome::Delivered(evidence), true,
        ).await.map(|(_, staged)| staged)
    }

    async fn stage_delegation(
        &self,
        turn_id: &str,
        call_id: &str,
        inputs: PlanScopeInputs,
        outcome: DispatchOutcome<'_>,
        native_followup: bool,
    ) -> Result<(String, Option<StagedPlanUpdate<'_>>), serde_json::Error> {
        let verified_evidence = match outcome {
            DispatchOutcome::Open => None,
            DispatchOutcome::Unlaunched(text) | DispatchOutcome::Delivered(text) => Some(text),
        };
        let id = delegation_id(turn_id, call_id)?;
        let key = format!("{INVENTORY_ID_PREFIX}{id}");
        let current = self.current.lock().await;
        // Only dispatch opens coverage. A late settlement must not recreate a
        // plan or row that disappeared during a rollback or branch change.
        if verified_evidence.is_some() && current.lineage.requirements.get(&key).is_none_or(|row| {
            // The two native settlement paths must not cross ownership.
            row.inventory.as_ref().is_some_and(|item| {
                if native_followup { item.spawn.is_some() } else { item.native_followup }
            })
        }) {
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
                    && (verified_evidence.is_none() || PlanLineage::requirement_completed(requirement)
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
        if let Some(evidence) = verified_evidence
            && !PlanLineage::requirement_completed(requirement)
            && !retired
        {
            if matches!(outcome, DispatchOutcome::Unlaunched(_))
                && let Some(item) = requirement.inventory.as_mut()
            {
                item.unlaunched = true;
            }
            requirement.record_inventory_disposition(InventoryDisposition {
                status: InventoryStatus::Verified,
                evidence: evidence.to_string(),
                validation_receipt_id: None,
                worker_proof: None,
            });
        }
        let settled = verified_evidence.map(|_| format!("{INVENTORY_ID_PREFIX}{id}"));
        Ok((id, StagedPlanUpdate::host(current, next, HostEdit::Delegation { settled })))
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
        Ok(StagedPlanUpdate::host(current, next, HostEdit::Steering))
    }
}
