//! How one assignment builds on the attempt of another: taking it over or reviewing it.

use serde::Deserialize;
use serde::Serialize;

use crate::AssignmentId;
use crate::AttemptId;
use crate::AttemptState;

use super::CriterionStatus;

/// One exact attempt. A later correction of the same assignment is a different attempt.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AttemptRef {
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
}

/// Fixed at admission, like the rest of the assignment.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssignmentRelation {
    /// Continues the unfinished work of this ended attempt.
    TakesOver(AttemptRef),
    /// Judges the result of this ended attempt against its own criteria.
    Reviews(AttemptRef),
}

impl AssignmentRelation {
    pub fn target(&self) -> AttemptRef {
        match self {
            Self::TakesOver(target) | Self::Reviews(target) => *target,
        }
    }

    pub fn is_review(&self) -> bool {
        matches!(self, Self::Reviews(_))
    }
}

/// One review of an attempt, as its reviewer stands now.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttemptReview {
    pub reviewer: String,
    pub assignment_id: AssignmentId,
    pub state: AttemptState,
    /// Empty until the reviewer has sealed a completed receipt.
    pub verdicts: Vec<(String, CriterionStatus)>,
}

/// What several reviewers together say about one criterion.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct CriterionReview {
    pub criterion_id: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub confirmed_by: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub disputed_by: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewAgreement {
    /// No reviewer has given a verdict yet.
    Pending,
    /// Every verdict so far confirms its criterion.
    Confirmed,
    /// Every reviewer who judged a disputed criterion disputes it.
    Disputed,
    /// Reviewers contradict each other on at least one criterion.
    Split,
}

/// The reviews of one exact attempt, counted by criterion. It is evidence for the root, never
/// acceptance.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ReviewTally {
    pub attempt_id: AttemptId,
    pub agreement: ReviewAgreement,
    pub criteria: Vec<CriterionReview>,
    /// Reviewers still at work.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<String>,
    /// Reviewers that ended without a verdict.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub without_verdict: Vec<String>,
}

impl ReviewTally {
    /// `None` when nobody was asked to review the attempt.
    pub fn count(attempt_id: AttemptId, reviews: Vec<AttemptReview>) -> Option<Self> {
        if reviews.is_empty() {
            return None;
        }
        let mut tally = Self {
            attempt_id,
            agreement: ReviewAgreement::Pending,
            criteria: Vec::new(),
            pending: Vec::new(),
            without_verdict: Vec::new(),
        };
        for review in reviews {
            if !review.state.is_terminal() {
                tally.pending.push(review.reviewer);
                continue;
            }
            if review.verdicts.is_empty() {
                tally.without_verdict.push(review.reviewer);
                continue;
            }
            for (criterion_id, status) in review.verdicts {
                let index = tally.criteria.iter().position(|row| row.criterion_id == criterion_id)
                    .unwrap_or_else(|| {
                        tally.criteria.push(CriterionReview { criterion_id, ..Default::default() });
                        tally.criteria.len() - 1
                    });
                let row = &mut tally.criteria[index];
                match status {
                    CriterionStatus::Passed => row.confirmed_by.push(review.reviewer.clone()),
                    CriterionStatus::Failed => row.disputed_by.push(review.reviewer.clone()),
                    CriterionStatus::NotRun => {}
                }
            }
        }
        let disputed = |row: &&CriterionReview| !row.disputed_by.is_empty();
        tally.agreement = if tally.criteria.is_empty() {
            ReviewAgreement::Pending
        } else if tally.criteria.iter().filter(disputed).any(|row| !row.confirmed_by.is_empty()) {
            ReviewAgreement::Split
        } else if tally.criteria.iter().any(|row| disputed(&row)) {
            ReviewAgreement::Disputed
        } else {
            ReviewAgreement::Confirmed
        };
        Some(tally)
    }
}
