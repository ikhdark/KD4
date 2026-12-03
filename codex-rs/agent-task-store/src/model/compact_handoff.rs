use serde::Deserialize;
use serde::Serialize;
use std::collections::HashSet;

use super::AssignmentAdmissionOrigin;
use super::Attempt;

/// Parent-selected V1 wire contract for the initial message-only dispatch.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompactHandoffContract {
    pub finding_ids: Vec<String>,
    pub dispositions: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompactHandoff {
    v: u32,
    findings: Vec<CompactFinding>,
    unresolved_ids: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CompactFinding {
    id: String,
    disposition: String,
    claim: String,
    evidence: Vec<String>,
}

impl AssignmentAdmissionOrigin {
    pub fn compact_handoff_for(&self, attempt: &Attempt) -> Option<&CompactHandoffContract> {
        // An ordinary follow-up makes a new attempt, not a new opt-in dispatch.
        match self {
            Self::LegacyMessage {
                compact_handoff, ..
            } if attempt.ordinal == 0 => compact_handoff.as_ref(),
            _ => None,
        }
    }
}

impl CompactHandoffContract {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.finding_ids.len() > 128 || !unique_labels(&self.finding_ids) {
            return Err("finding_ids must contain at most 128 unique IDs");
        }
        if !(1..=32).contains(&self.dispositions.len()) || !unique_labels(&self.dispositions) {
            return Err("dispositions must contain 1 through 32 unique labels");
        }
        Ok(())
    }

    /// Check shape and declared scope only; this does not authenticate evidence
    /// references or imply that any reported finding or disposition is correct.
    pub fn parse_report(&self, summary: &str) -> Result<CompactHandoff, &'static str> {
        self.validate()?;
        if summary.len() > 32 * 1024 {
            return Err("report exceeds the 32 KiB compact handoff limit");
        }
        let report: CompactHandoff = serde_json::from_str(summary)
            .map_err(|_| "report must be one V1 JSON object with findings and unresolved_ids")?;
        if report.v != 1 {
            return Err("report version must be 1");
        }
        let expected: HashSet<&str> = self.finding_ids.iter().map(String::as_str).collect();
        let mut reported = HashSet::new();
        for finding in &report.findings {
            if !expected.contains(finding.id.as_str()) || !reported.insert(finding.id.as_str()) {
                return Err("findings contains an unassigned or duplicate ID");
            }
            if !self.dispositions.contains(&finding.disposition) {
                return Err("finding disposition is outside the declared vocabulary");
            }
            if finding.claim.trim().is_empty()
                || finding.evidence.iter().any(|item| item.trim().is_empty())
            {
                return Err("claims and any provided evidence references must be nonblank");
            }
        }
        let mut unresolved = HashSet::new();
        for id in &report.unresolved_ids {
            if !expected.contains(id.as_str()) || !unresolved.insert(id.as_str()) {
                return Err("unresolved_ids contains an unassigned or duplicate ID");
            }
        }
        if expected.iter().any(|id| !reported.contains(id) && !unresolved.contains(id)) {
            return Err("report omits an assigned ID from both findings and unresolved_ids");
        }
        Ok(report)
    }
}

fn unique_labels(labels: &[String]) -> bool {
    let mut seen = HashSet::new();
    labels.iter().all(|label| {
        (1..=128).contains(&label.len())
            && label.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':')
            })
            && seen.insert(label)
    })
}
