//! Delegation reconciles custody, not the user's underlying requirement.
//! Counts describe criterion bindings, never distinct inputs or examined items.
use serde::Deserialize;
use serde::Serialize;

const DELIVERY_IS_NOT_ACCEPTANCE: &str =
    "Delivery does not establish substantive examination or final acceptance.";

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReceiptScope {
    pub report_only: usize,
    pub source_acquisition: usize,
    pub check_only: usize,
    pub execution_only: usize,
    /// A subset of the above, not additional observations.
    pub historical_only: usize,
    pub prior_attempts_excluded: u8,
}

impl std::fmt::Display for ReceiptScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Receipt delivery only. Criteria reported passed: {} report-only, {} source acquisition, {} check-only, {} other execution ({} historical). Prior attempts excluded: {}. {DELIVERY_IS_NOT_ACCEPTANCE}",
            self.report_only,
            self.source_acquisition,
            self.check_only,
            self.execution_only,
            self.historical_only,
            self.prior_attempts_excluded,
        )
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "disposition",
    content = "mechanical_criteria",
    rename_all = "snake_case"
)]
pub enum Settlement {
    AwaitingReceipt,
    /// No later observation can repair this attempt's seal or negative verdict.
    Ineligible,
    /// A live source, prerequisite or pending gate can change on this attempt.
    Recheck,
    ReceiptOnly(ReceiptScope),
}

/// Only post-seal verdicts bound to this receipt are assessment facts.
/// Dispatch, waivers and pre-seal permissions can never supply them.
pub enum GateFact {
    Pending,
    Rejected,
    Cleared,
    ReceiptReviewPassed,
    ReceiptVerificationPassed,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubstantiveCoverage {
    Unproven,
    RootReviewAttested,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Acceptance {
    Unproven,
    Rejected,
    /// Explicit verdicts on this attempt, not acceptance of an integrated candidate.
    RootGatesPassedOnly,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DelegationCoverage {
    #[serde(flatten)]
    pub settlement: Settlement,
    pub substantive: SubstantiveCoverage,
    pub acceptance: Acceptance,
}

impl DelegationCoverage {
    pub fn assess(receipt: Settlement, gates: impl IntoIterator<Item = GateFact>) -> Self {
        let mut pending = false;
        let mut reviewed = false;
        let mut verified = false;
        for gate in gates {
            match gate {
                GateFact::Rejected => {
                    return Self {
                        settlement: Settlement::Ineligible,
                        substantive: SubstantiveCoverage::Unproven,
                        acceptance: Acceptance::Rejected,
                    };
                }
                GateFact::Pending => pending = true,
                GateFact::Cleared => {}
                GateFact::ReceiptReviewPassed => reviewed = true,
                GateFact::ReceiptVerificationPassed => verified = true,
            }
        }
        let settlement = match receipt {
            Settlement::ReceiptOnly(_) if pending => Settlement::Recheck,
            other => other,
        };
        // Neither narrative, acquisition nor execution is an assessment.
        // Historical evidence is useful for delivery but cannot certify current work.
        let review = reviewed
            && matches!(settlement, Settlement::ReceiptOnly(scope) if scope.historical_only == 0);
        Self {
            settlement,
            substantive: if review {
                SubstantiveCoverage::RootReviewAttested
            } else {
                SubstantiveCoverage::Unproven
            },
            acceptance: if review && verified {
                Acceptance::RootGatesPassedOnly
            } else {
                Acceptance::Unproven
            },
        }
    }
}
