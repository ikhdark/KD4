//! Owns what a turn may claim about completion when it stops.

use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnCompletionAssessment;
use codex_protocol::protocol::WarningEvent;

use crate::plan_store::PlanExecutionSnapshot;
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

/// Labels an answer whose plan evidence went stale between its assessment and
/// its publication, and returns the warning that is owed for it. Requirements
/// that the assessment already named are not repeated. The caller holds the
/// plan publication guard and has just checked `plan` again.
pub(crate) fn label_stale_validation_at_publication(
    completion_assessment: &mut Option<TurnCompletionAssessment>,
    plan: &PlanExecutionSnapshot,
) -> Option<String> {
    // Validation that no longer matches the inputs is a label on the
    // answer. Like open plan steps, it never withholds one.
    let labelled = completion_assessment.as_ref()
        .and_then(|assessment| assessment.task_disposition.as_ref())
        .map_or(&[][..], |disposition| &disposition.unmet_obligations);
    let gaps = plan.obligations.unresolved.iter()
        .filter(|id| plan.stale_validation_ids.contains(*id) && !labelled.contains(id))
        .map(|id| {
            let reason = plan.stale_validation_reasons.get(id).copied()
                .unwrap_or("receipt no longer matches the current inputs");
            format!("Declared plan requirement {id} is unresolved at final publication: retained native validation receipt rejected: {reason}.")
        })
        .collect::<Vec<_>>();
    if gaps.is_empty() {
        return None;
    }
    let assessment = completion_assessment.get_or_insert_with(Default::default);
    let disposition = TaskSettlement::HandoffWithGaps.record(
        &mut assessment.task_disposition,
        "live plan publication guard",
    );
    disposition.plan_revision = Some(plan.revision.clone());
    disposition.unmet_obligations.clone_from(&plan.obligations.unresolved);
    let message = gaps.join(" ");
    assessment.verification_gaps.extend(gaps);
    Some(message)
}

impl TurnExecutionControl {
    /// Retain known check failures and declared scope debt at the terminal boundary.
    /// A completed checklist is not task-acceptance proof, but an unresolved
    /// owner requirement must not disappear from warnings, resume or child handoffs.
    pub(crate) fn completion_assessment(
        &self,
        mutation_revision: u64,
        additional_gap: Option<String>,
    ) -> codex_protocol::protocol::TurnCompletionAssessment {
        let unmet = self.plan.as_ref().map(|plan| plan.obligations.unresolved.clone()).unwrap_or_default();
        let mut evidence_refs = self.failed_validation_checks.iter()
            .map(|check| format!("native:validation:{check}")).collect::<Vec<_>>();
        if let Some(plan) = &self.plan {
            evidence_refs.push(format!("native:plan:{}", plan.revision));
        }
        let failed_checks: Vec<String> = self.failed_validation_checks.iter().map(|check| {
            self.validation_check_descriptions.get(check).cloned().unwrap_or_else(|| check.clone())
        }).collect();
        let validation_uncertainty =
            (!failed_checks.is_empty() || !self.pending_validation_processes.is_empty()
                || self.validation_log_capture_incomplete).then(|| {
                codex_protocol::protocol::TurnValidationUncertainty {
                    version: 1,
                    failed_checks: failed_checks.iter().take(4)
                        .map(|check| check.chars().take(192).collect())
                        .collect(),
                    // The launch identity describes which validation lacks a terminal
                    // observation. A process ID would be stale across recovery.
                    pending_checks: self.pending_validation_processes.values().take(4)
                        .map(|pending| format!(
                            "One of {} pending: validation check {} had no terminal result at settlement.",
                            self.pending_validation_processes.len(), pending.check,
                        ))
                        .collect(),
                    capture_incomplete: self.validation_log_capture_incomplete,
                }
            });
        let settlement = if !unmet.is_empty()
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
                ..settlement.disposition("host_declared_plan_and_native_validation; not independent task acceptance")
            }),
            validation_uncertainty,
            failed_checks,
            verification_gaps: self.plan.iter().flat_map(|plan| {
                plan.obligations.unresolved.iter().map(|id| {
                    let text = plan.requirement_texts.get(id).map(String::as_str)
                        .unwrap_or("text unavailable in owner snapshot");
                    let end = text.char_indices().nth(320).map_or(text.len(), |(offset, _)| offset);
                    let suffix = if end == text.len() { "" } else { " (excerpt)" };
                    let validation = plan.stale_validation_reasons.get(id)
                        .map(|reason| format!(" Retained native validation receipt rejected: {reason}."))
                        .unwrap_or_default();
                    format!(
                        "Declared plan requirement {id} is unresolved (plan revision {}); requirement: {:?}{suffix}.{validation}",
                        plan.revision, &text[..end],
                    )
                })
            }).chain(additional_gap).collect(),
            ..Default::default()
        }
    }

    pub(crate) fn obligation_stop_assessment(
        &self,
        mutation_revision: u64,
        blocked: &RequiredToolTerminal,
    ) -> codex_protocol::protocol::TurnCompletionAssessment {
        let mut assessment = self.completion_assessment(
            mutation_revision,
            Some(blocked.message.clone()),
        );
        if let Some(disposition) = assessment.task_disposition.as_mut() {
            // Keep all unresolved IDs, including siblings of a blocked operation.
            // This receipt never claims every obligation was attempted or blocked.
            disposition.evidence_refs.push(format!("native:required_tool:{}", blocked.call_id));
            TaskSettlement::RequiredOperationBlocked.apply(disposition);
        }
        assessment
    }
}
