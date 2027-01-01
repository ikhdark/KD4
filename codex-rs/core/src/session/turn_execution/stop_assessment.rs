//! Owns what a turn may claim about completion when it stops.

use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;
use codex_utils_absolute_path::AbsolutePathBuf;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::TurnExecutionControl;
use crate::task_disposition::TaskSettlement;
use crate::tools::parallel::required_terminal::RequiredToolTerminal;

/// Steering kind of the warning that an answer is not a verified completion.
const UNVERIFIED_COMPLETION_WARNING: &str = "unverified_completion_warning";

/// Tells the client that the answer it gets is not a verified completion.
pub(crate) async fn warn_unverified_completion(
    sess: &Session,
    turn_context: &TurnContext,
    message: String,
) {
    sess.send_event(turn_context, EventMsg::Warning(WarningEvent { message }))
        .await;
    sess.note_steering(turn_context, "warning", UNVERIFIED_COMPLETION_WARNING).await;
}

impl TurnExecutionControl {
    /// Retain known check failures and declared scope debt at the terminal boundary.
    /// A completed checklist is not task-acceptance proof, but an unresolved
    /// owner requirement must not disappear from warnings, resume or child handoffs.
    pub(crate) async fn completion_assessment(
        &self,
        workspace: &AbsolutePathBuf,
        mutation_revision: u64,
        additional_gap: Option<String>,
    ) -> codex_protocol::protocol::TurnCompletionAssessment {
        let unmet = self.plan.as_ref().map(|plan| plan.obligations.unresolved.clone()).unwrap_or_default();
        let failures = self.checks.standing_failures(workspace).await;
        let mut evidence_refs = failures.calls.iter()
            .map(|call| format!("native:call:{call}")).collect::<Vec<_>>();
        if let Some(plan) = &self.plan {
            evidence_refs.push(format!("native:plan:{}", plan.revision));
        }
        let pending_checks = self.running_check_names().into_iter()
            .map(|names| format!("{names} had no result when the turn ended."))
            .collect::<Vec<_>>();
        let capture_incomplete = self.checks.log_incomplete;
        let validation_uncertainty = (!pending_checks.is_empty() || capture_incomplete).then_some(
            codex_protocol::protocol::TurnValidationUncertainty { version: 1, pending_checks, capture_incomplete },
        );
        let settlement = if !unmet.is_empty()
            || !failures.sentences.is_empty()
            || validation_uncertainty.is_some()
            || additional_gap.is_some()
        {
            TaskSettlement::HandoffWithGaps
        } else if self.plan_completed()
            && self.plan.as_ref().is_some_and(|plan| plan.obligations.completed > 0)
        {
            // Only the current input's checklist is accounted for. Neither an
            // inherited checklist nor an empty set of failures proves acceptance.
            TaskSettlement::ChecklistOnly
        } else {
            TaskSettlement::Unverified
        };
        codex_protocol::protocol::TurnCompletionAssessment {
            task_disposition: Some(codex_protocol::protocol::TurnTaskDisposition {
                plan_revision: self.plan.as_ref().map(|plan| plan.revision.clone()),
                input_revision: Some(self.input_revision.to_string()),
                mutation_revision,
                unmet_obligations: unmet,
                evidence_refs,
                ..settlement.disposition("host_declared_plan_and_observed_failures; not independent task acceptance")
            }),
            validation_uncertainty,
            failed_checks: failures.sentences,
            verification_gaps: self.plan.iter().flat_map(|plan| plan.open_work.iter().cloned())
                .chain(additional_gap).collect(),
            ..Default::default()
        }
    }

    pub(crate) async fn obligation_stop_assessment(
        &self,
        workspace: &AbsolutePathBuf,
        mutation_revision: u64,
        blocked: &RequiredToolTerminal,
    ) -> codex_protocol::protocol::TurnCompletionAssessment {
        let mut assessment = self.completion_assessment(
            workspace,
            mutation_revision,
            Some(blocked.message.clone()),
        ).await;
        if let Some(disposition) = assessment.task_disposition.as_mut() {
            // Keep all unresolved IDs, including siblings of a blocked operation.
            // This receipt never claims every obligation was attempted or blocked.
            disposition.evidence_refs.push(format!("native:required_tool:{}", blocked.call_id));
            TaskSettlement::RequiredOperationBlocked.apply(disposition);
        }
        assessment
    }
}
