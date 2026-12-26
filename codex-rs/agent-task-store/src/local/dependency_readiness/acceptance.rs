//! Owns the subscription that reports when selected acceptance criteria become satisfied.

use serde::Deserialize;

use super::ReadinessWake;
use super::super::*;

/// Explicit, attempt-fenced selection; never shorthand for whole-task acceptance.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptanceTarget {
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    pub criterion_ids: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AcceptanceObservation {
    pub target: AcceptanceTarget,
    pub criteria: Vec<crate::CriterionAssessment>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AcceptanceReadiness {
    pub cursor: String,
    pub satisfied: bool,
    pub observations: Vec<AcceptanceObservation>,
    #[serde(skip)]
    terminal_gap: Option<TerminalGap>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TerminalGap {
    LiveEvidence,
    Fixed,
}

impl AcceptanceReadiness {
    pub fn has_fixed_terminal_gap(&self) -> bool {
        self.terminal_gap == Some(TerminalGap::Fixed)
    }
}

/// Reuses the root-state poller, with no task lifetime beyond the caller's wait.
pub struct AcceptanceSubscription {
    wake: ReadinessWake,
    root: String,
    caller: Option<(AssignmentId, AttemptId)>,
    targets: Vec<AcceptanceTarget>,
}

const ACCEPTANCE_TARGETS_UNIQUE_AND_SELECTED: &str =
    "acceptance requires unique targets and nonempty criterion selections";

impl LocalAgentTaskStore {
    pub async fn subscribe_acceptance(
        &self,
        root: String,
        caller: Option<(AssignmentId, AttemptId)>,
        mut targets: Vec<AcceptanceTarget>,
    ) -> StoreResult<AcceptanceSubscription> {
        if targets.is_empty() {
            return Err(StoreError::InvalidAssignment("acceptance targets cannot be empty".into()));
        }
        targets.sort_by_key(|target| target.assignment_id.to_string());
        let mut seen = HashSet::new();
        for target in &mut targets {
            if !seen.insert(target.assignment_id) || target.criterion_ids.is_empty() {
                return Err(StoreError::InvalidAssignment(ACCEPTANCE_TARGETS_UNIQUE_AND_SELECTED.into()));
            }
            target.criterion_ids.sort();
            target.criterion_ids.dedup();
        }
        Ok(AcceptanceSubscription {
            wake: ReadinessWake::register(self, &root),
            root,
            caller,
            targets,
        })
    }
}

const REPORT_ONLY_REASON: &str = "explicit report_only policy; sealed claim, not independent verification";
const REPORT_ONLY_UNMET: &str = "explicit report_only policy; no applicable sealed passing claim";

impl AcceptanceSubscription {
    pub async fn observe(&mut self) -> StoreResult<AcceptanceReadiness> {
        let mut transaction = self.wake.begin_observation().await?;
        if let Some((assignment_id, attempt_id)) = self.caller {
            let assignment = load_assignment_tx(&mut transaction, assignment_id).await?;
            let attempt = load_current_attempt_tx(&mut transaction, assignment_id).await?;
            if assignment.root_session_id != self.root || attempt.attempt_id != attempt_id
                || attempt.state != AttemptState::Active {
                return Err(StoreError::AttemptNotActive(attempt_id));
            }
        }
        let mut observations = Vec::new();
        let mut terminal_gap = None;
        for target in &self.targets {
            let assignment = load_assignment_tx(&mut transaction, target.assignment_id).await?;
            if assignment.root_session_id != self.root {
                return Err(StoreError::RootSessionMismatch {
                    expected: self.root.clone(), requested: assignment.root_session_id,
                });
            }
            let attempt = load_current_attempt_tx(&mut transaction, target.assignment_id).await?;
            if attempt.attempt_id != target.attempt_id {
                return Err(StoreError::AttemptNotActive(target.attempt_id));
            }
            let criteria = effective_criteria(&assignment, attempt.amendment.as_ref());
            for id in &target.criterion_ids {
                if !criteria.iter().any(|criterion| criterion.id == *id) {
                    return Err(StoreError::InvalidAssignment(format!(
                        "acceptance criterion {id:?} is not in the current attempt contract"
                    )));
                }
            }
            let receipt = load_receipt_tx(&mut transaction, &attempt).await?
                .map(|(receipt, _)| receipt)
                .filter(|receipt| receipt.supports_current_contract(&assignment, &attempt));
            let (assessed, evidence) = source_inspection::assess_selected_tx(
                &mut transaction, &assignment, &attempt,
                receipt.as_ref().map_or(&[], |receipt| receipt.criterion_results.as_slice()),
                receipt.as_ref().map_or(&[], |receipt| receipt.validation_call_ids.as_slice()),
                receipt.is_none() && attempt.state == AttemptState::Active,
                Some(&target.criterion_ids),
            ).await?;
            self.wake.observes_live_source |= evidence.live;
            let mut report_only_unmet = false;
            let selected: Vec<_> = target.criterion_ids.iter().map(|id| {
                assessed.iter().find(|assessment| assessment.criterion_id == *id).cloned()
                    .unwrap_or_else(|| {
                        let satisfied = receipt.as_ref().is_some_and(|receipt|
                            receipt.criterion_results.iter().any(|result|
                                result.criterion_id == *id && result.status == CriterionStatus::Passed));
                        report_only_unmet |= !satisfied;
                        crate::CriterionAssessment {
                            criterion_id: id.clone(),
                            satisfied,
                            reason: if satisfied { REPORT_ONLY_REASON } else { REPORT_ONLY_UNMET }.into(),
                        }
                    })
            }).collect();
            if attempt.state.is_terminal() && selected.iter().any(|criterion| !criterion.satisfied) {
                // A terminal worker cannot add proof. Only a live evidence
                // gap may heal without a different attempt. A fixed gap on
                // any target blocks readiness for the entire selection.
                if report_only_unmet || evidence.fixed_gap || !evidence.live {
                    terminal_gap = Some(TerminalGap::Fixed);
                } else if terminal_gap.is_none() {
                    terminal_gap = Some(TerminalGap::LiveEvidence);
                }
            }
            observations.push(AcceptanceObservation { target: target.clone(), criteria: selected });
        }
        transaction.rollback().await?;
        let cursor = hash_bytes(&serde_json::to_vec(&observations)?);
        Ok(AcceptanceReadiness {
            cursor,
            satisfied: observations.iter().all(|observation| observation.criteria.iter().all(|criterion| criterion.satisfied)),
            observations,
            terminal_gap,
        })
    }

    /// Initial status, a terminal fixed blocker, or a distinct satisfied selection.
    /// No receipt, gate, sibling operation or task state is changed by a wake.
    pub async fn next(&mut self, after_cursor: Option<&str>) -> StoreResult<AcceptanceReadiness> {
        loop {
            let state = self.observe().await?;
            if after_cursor.is_none()
                || state.terminal_gap == Some(TerminalGap::Fixed)
                || state.satisfied && after_cursor != Some(state.cursor.as_str())
            {
                return Ok(state);
            }
            self.wake.wait_for_change().await?;
        }
    }
}
