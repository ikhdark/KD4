//! Owns how much of the text that a trim retires is expected to be shown again.
//!
//! An early trim pays only while the retired text stays out of the history. How much
//! of it returns depends on the work, so each trim is measured. The measurements of
//! other threads are where a thread starts from, and its own soon outweigh them.

use crate::context_manager::ContextManager;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

use super::relief_ledger::ReliefLedger;
use super::trim_experience;

/// Recorded trims at the limit saw about an eighth of their text shown again.
const PRIOR_SHARE: f64 = 0.125;
/// Measured trims that the prior counts for, and that all other threads count for
/// against a thread's own. Of the weights tried on 34 recorded trims, in the order
/// they happened, these missed the next share by the least.
const PRIOR_WEIGHT: f64 = 8.0;
const OTHERS_WEIGHT: f64 = 1.0;

fn weighted_mean(start: f64, weight: f64, measured: &[f64]) -> f64 {
    (start * weight + measured.iter().sum::<f64>()) / (weight + measured.len() as f64)
}

/// The share to expect of the next trim of this thread.
pub(super) async fn expected_returned_share(
    sess: &Session,
    turn_context: &TurnContext,
    history: &ContextManager,
) -> f64 {
    let ledger = ReliefLedger::of(sess);
    ledger.measure_returned(history);
    let others = match ledger.returned_to_others(&turn_context.sub_id) {
        Some(others) => others,
        None => {
            let shares = trim_experience::shares_of_others(
                &turn_context.config.sqlite_home, &sess.thread_id.to_string(),
            ).await;
            let others = weighted_mean(PRIOR_SHARE, PRIOR_WEIGHT, &shares);
            ledger.note_returned_to_others(&turn_context.sub_id, others);
            others
        }
    };
    weighted_mean(others, OTHERS_WEIGHT, &ledger.returned_here())
}

/// Keep what this session's trims saw return. Call before a summary can take their
/// checkpoints out of the history, and when a turn ends: the next one can be in
/// another process, or never come.
pub(crate) async fn remember_returned_shares(sess: &Session, turn_context: &TurnContext) {
    let ledger = ReliefLedger::of(sess);
    if !ledger.has_trimmed() {
        return;
    }
    let history = sess.clone_history().await;
    ledger.measure_returned(&history);
    for (event_id, share) in ledger.unstored_shares() {
        let stored = trim_experience::record(
            &turn_context.config.sqlite_home, &sess.thread_id.to_string(), &event_id, share,
        ).await;
        if !stored {
            return;
        }
        ledger.note_stored(&event_id, share);
        sess.record_diagnostic("retired_text_returned", serde_json::json!({
            "turn_id": turn_context.sub_id, "event_id": event_id, "share": share,
        })).await;
    }
}
