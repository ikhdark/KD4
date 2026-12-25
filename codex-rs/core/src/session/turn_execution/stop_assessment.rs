//! Owns what a turn may claim about completion when it stops.

use crate::session::turn_execution::TurnExecutionControl;
use crate::task_disposition::TaskSettlement;
use crate::tools::parallel::required_terminal::RequiredToolTerminal;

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
