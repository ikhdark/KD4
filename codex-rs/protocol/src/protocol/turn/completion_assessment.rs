//! Summarizes what the host observed about task completion.

use std::collections::HashSet;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

const NOT_VERIFIED_COMPLETION: &str = "This turn is not a verified completion of that scope.";
const HOST_OBSERVATIONS_SCOPE: &str =
    "(not acceptance or test authorization). Missing attribution does not require tests; follow applicable user instructions, including intentional omission. Input attribution is not proof that changed behavior was exercised. Saved process identities are not live or callable handles.";
const VALIDATION_UNCERTAINTY_HEADING: &str = "\nNative validation uncertainty at turn settlement:";
const LOG_CAPTURE_INCOMPLETE: &str =
    "\n- At least one validation command log capture was incomplete; this does not change the observed check exit status.";
const PENDING_CHECK_SAMPLE: &str =
    "pending check sample (terminal result not observed; older totals unknown)";
const PENDING_CHECKS: &str = "pending checks (terminal result not observed)";
const OBSERVATIONS_OMITTED: &str =
    "\n[additional observations omitted; see the turn timing record]";

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnCompletionAssessment {
    /// Versioned declared-scope verdict, independent of diagnostic severity.
    /// Missing on older records means unavailable, never inferred complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub task_disposition: Option<TurnTaskDisposition>,
    /// Bounded unresolved questions for resume. Never passing proof or live handles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub validation_uncertainty: Option<TurnValidationUncertainty>,
    pub failed_checks: Vec<String>,
    pub verification_gaps: Vec<String>,
    pub advisories: Vec<String>,
}

/// Host assessment of a finite declared contract, not all natural-language intent.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[ts(export_to = "v2/")]
pub struct TurnTaskDisposition {
    pub schema_version: u32,
    pub plan_revision: Option<String>,
    pub input_revision: Option<String>,
    pub mutation_revision: u64,
    pub request_state: String,
    pub artifact_state: String,
    pub terminal_action: String,
    pub unmet_obligations: Vec<String>,
    pub evidence_refs: Vec<String>,
    pub authority: String,
}

impl TurnCompletionAssessment {
    /// Material diagnostics only; advisories are not failed task requirements.
    pub fn verification_warning(&self) -> Option<String> {
        (!self.failed_checks.is_empty() || !self.verification_gaps.is_empty()).then(|| {
            format!(
                "{} {NOT_VERIFIED_COMPLETION}",
                self.failed_checks
                    .iter()
                    .chain(&self.verification_gaps)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        })
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnValidationUncertainty {
    pub version: u8,
    pub failed_checks: Vec<String>,
    /// Checks with no terminal observation at settlement, not live operations.
    pub pending_checks: Vec<String>,
    /// True only for observed capture loss; false is not proof of full capture.
    pub capture_incomplete: bool,
}

impl TurnCompletionAssessment {
    /// Bounded host observations, never acceptance or execution authority.
    pub fn bounded_summary(&self, turn_id: &str) -> Option<String> {
        let uncertainty = self.validation_uncertainty.as_ref().filter(|evidence| {
            evidence.version == 1
                && (evidence.capture_incomplete
                    || !evidence.failed_checks.is_empty() || !evidence.pending_checks.is_empty())
        });
        if uncertainty.is_none()
            && self.failed_checks.is_empty()
            && self.verification_gaps.is_empty()
            && self.advisories.is_empty()
        {
            return None;
        }
        let mut result = format!(
            "Host completion observations for turn {turn_id} {HOST_OBSERVATIONS_SCOPE}"
        );
        let mut additional_failures = Vec::new();
        let mut pending_checks = &[][..];
        if let Some(evidence) = uncertainty {
            result.push_str(VALIDATION_UNCERTAINTY_HEADING);
            if evidence.capture_incomplete {
                result.push_str(LOG_CAPTURE_INCOMPLETE);
            }
            // The native producer can store a bounded projection of the legacy list.
            // Recognize that exact projection; otherwise only exact text identifies a
            // duplicate. The persisted lists carry no per-entry check identity.
            let is_legacy_projection = evidence.failed_checks.len()
                == self.failed_checks.len().min(4)
                && self
                    .failed_checks
                    .iter()
                    .zip(&evidence.failed_checks)
                    .all(|(legacy, native)| legacy.chars().take(192).eq(native.chars()));
            if !evidence.failed_checks.is_empty() && !is_legacy_projection {
                let mut seen: HashSet<_> = self.failed_checks.iter().map(String::as_str).collect();
                additional_failures.extend(
                    evidence
                        .failed_checks
                        .iter()
                        .filter(|check| seen.insert(check.as_str())),
                );
            }
            pending_checks = &evidence.pending_checks;
        }

        Self::append_observations(
            &mut result,
            "failed checks",
            &self.failed_checks,
            &additional_failures,
        );
        Self::append_observations(
            &mut result,
            if pending_checks.len() == 4 {
                PENDING_CHECK_SAMPLE
            } else {
                PENDING_CHECKS
            },
            pending_checks,
            &[],
        );
        Self::append_observations(&mut result, "verification gaps", &self.verification_gaps, &[]);
        Self::append_observations(&mut result, "advisories", &self.advisories, &[]);
        Some(result)
    }

    fn append_observations(
        result: &mut String,
        label: &str,
        entries: &[String],
        additional: &[&String],
    ) {
        let count = entries.len() + additional.len();
        if count == 0 {
            return;
        }
        result.push_str(&format!("\n{label} ({count}):"));
        for entry in entries.iter().chain(additional.iter().copied()).take(4) {
            let text = entry.chars().take(192).collect::<String>();
            result.push_str(&format!("\n- {text}"));
            if text.len() < entry.len() {
                result.push_str(" [truncated]");
            }
        }
        if count > 4 {
            result.push_str(OBSERVATIONS_OMITTED);
        }
    }
}
