//! Owns rendering what several reviewers say about one worker's attempt.

use codex_agent_task_store::ReviewAgreement;
use codex_agent_task_store::ReviewTally;

const NOT_ACCEPTANCE: &str = "Check a dispute at its cited location before you act on it.";

/// One paragraph for the root, delivered with each reviewer's own result.
pub(crate) fn review_notice(worker: &str, tally: &ReviewTally) -> String {
    let agreement = match tally.agreement {
        ReviewAgreement::Pending => "no verdict yet",
        ReviewAgreement::Confirmed => "every verdict confirms the work",
        ReviewAgreement::Disputed => "reviewers dispute the work",
        ReviewAgreement::Split => "reviewers contradict each other",
    };
    let mut text = format!("Reviews of {worker}, attempt {}: {agreement}.", tally.attempt_id);
    for row in tally.criteria.iter().filter(|row| !row.disputed_by.is_empty()) {
        text.push_str(&format!(" {}: disputed by {}", row.criterion_id, row.disputed_by.join(", ")));
        if !row.confirmed_by.is_empty() {
            text.push_str(&format!(", confirmed by {}", row.confirmed_by.join(", ")));
        }
        text.push('.');
    }
    for (label, names) in [(" Still reviewing: ", &tally.pending), (" Ended without a verdict: ", &tally.without_verdict)] {
        if !names.is_empty() {
            text.push_str(label);
            text.push_str(&names.join(", "));
            text.push('.');
        }
    }
    if matches!(tally.agreement, ReviewAgreement::Disputed | ReviewAgreement::Split) {
        text.push(' ');
        text.push_str(NOT_ACCEPTANCE);
    }
    text
}
