//! Keeps a report that was refused only for its source reads, and the lines that the refusal showed,
//! until this turn seals a report.

use std::sync::Arc;

use codex_agent_task_store::AttemptId;

use crate::session::turn_context::TurnContext;

use super::SubmitAgentReceiptArgs;
use super::sources::{ShownLines, SourceRefusal};

/// The newest report of the attempt. What the host derives from it is built again when it is sealed.
pub(super) struct KeptReport {
    attempt: AttemptId,
    pub(super) args: SubmitAgentReceiptArgs,
    pub(super) gaps: String,
}

struct ShownToAttempt {
    attempt: AttemptId,
    lines: Vec<ShownLines>,
}

/// A newer report replaces the kept one, whatever becomes of it. The lines stay shown.
pub(super) fn withdraw(turn: &TurnContext) {
    turn.extension_data.remove::<KeptReport>();
}

pub(super) fn report(turn: &TurnContext, attempt: AttemptId) -> Option<Arc<KeptReport>> {
    turn.extension_data.get::<KeptReport>().filter(|kept| kept.attempt == attempt)
}

pub(super) fn shown(turn: &TurnContext, attempt: AttemptId) -> Vec<ShownLines> {
    turn.extension_data.get::<ShownToAttempt>()
        .filter(|shown| shown.attempt == attempt)
        .map(|shown| shown.lines.clone())
        .unwrap_or_default()
}

pub(super) fn keep(turn: &TurnContext, attempt: AttemptId, args: SubmitAgentReceiptArgs, refusal: &SourceRefusal) {
    let mut lines = shown(turn, attempt);
    lines.extend(refusal.shown.iter().cloned());
    turn.extension_data.insert(ShownToAttempt { attempt, lines });
    turn.extension_data.insert(KeptReport { attempt, args, gaps: refusal.gaps.clone() });
}

/// Nothing of the attempt is left to seal.
pub(super) fn clear(turn: &TurnContext) {
    withdraw(turn);
    turn.extension_data.remove::<ShownToAttempt>();
}
