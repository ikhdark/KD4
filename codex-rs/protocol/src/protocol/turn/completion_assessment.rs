//! Summarizes what the host observed about task completion.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

/// Recorded sessions are searched for these words.
pub const NOT_VERIFIED_COMPLETION: &str = "This turn is not a verified completion.";
const HOST_OBSERVATIONS_SCOPE: &str =
    "(observations of the host, not a verdict on the task). An entry does not by itself ask for another run; the user's instructions decide that.";
const LOG_CAPTURE_INCOMPLETE: &str =
    "\n- Part of the output of a check is missing from its log. Its exit status is not affected.";
const OBSERVATIONS_OMITTED: &str =
    "\n[additional observations omitted; see the turn timing record]";
const SHOWN_OBSERVATIONS: usize = 4;
const OBSERVATION_CHARS: usize = 320;

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnCompletionAssessment {
    /// Versioned declared-scope verdict, independent of diagnostic severity.
    /// Missing means unavailable, never inferred complete.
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
    fn pending_checks(&self) -> &[String] {
        self.validation_uncertainty.as_ref().map_or(&[], |uncertainty| &uncertainty.pending_checks)
    }

    /// Material diagnostics only; advisories are not failed task requirements.
    pub fn verification_warning(&self) -> Option<String> {
        let open = [&self.failed_checks, self.pending_checks(), &self.verification_gaps].concat();
        (!open.is_empty()).then(|| format!("{} {NOT_VERIFIED_COMPLETION}", open.join(" ")))
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnValidationUncertainty {
    pub version: u8,
    /// Checks with no terminal observation at settlement, not live operations.
    pub pending_checks: Vec<String>,
    /// True only for observed capture loss; false is not proof of full capture.
    pub capture_incomplete: bool,
}

impl TurnCompletionAssessment {
    /// Bounded host observations, never acceptance or execution authority.
    pub fn bounded_summary(&self, turn_id: &str) -> Option<String> {
        let log_incomplete = self.validation_uncertainty.as_ref()
            .is_some_and(|uncertainty| uncertainty.capture_incomplete);
        let sections = [
            ("failed checks", self.failed_checks.as_slice()),
            ("checks without a result", self.pending_checks()),
            ("verification gaps", &self.verification_gaps),
            ("advisories", &self.advisories),
        ];
        if !log_incomplete && sections.iter().all(|(_, entries)| entries.is_empty()) {
            return None;
        }
        let mut result = format!("Host completion observations for turn {turn_id} {HOST_OBSERVATIONS_SCOPE}");
        if log_incomplete {
            result.push_str(LOG_CAPTURE_INCOMPLETE);
        }
        for (label, entries) in sections {
            Self::append_observations(&mut result, label, entries);
        }
        Some(result)
    }

    fn append_observations(result: &mut String, label: &str, entries: &[String]) {
        if entries.is_empty() {
            return;
        }
        result.push_str(&format!("\n{label} ({}):", entries.len()));
        for entry in entries.iter().take(SHOWN_OBSERVATIONS) {
            let text = entry.chars().take(OBSERVATION_CHARS).collect::<String>();
            result.push_str(&format!("\n- {text}"));
            if text.len() < entry.len() {
                result.push_str(" [truncated]");
            }
        }
        if entries.len() > SHOWN_OBSERVATIONS {
            result.push_str(OBSERVATIONS_OMITTED);
        }
    }
}
