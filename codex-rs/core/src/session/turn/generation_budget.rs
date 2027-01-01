//! Logical-generation admission: ordinary requests, and the delivery-only ones that end a turn.
//!
//! The parent owns sampling and completion. Nothing here caps ordinary requests: repetition is
//! established by execution receipts and relevant state, never by a generation count.

use std::sync::Arc;

use crate::session::turn_failure::emit_status_affecting_turn_error;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::GenerationRequestDisposition;

use super::loop_state::TurnLoopState;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LogicalGenerationAdmission {
    Regular,
    Terminal,
    Exhausted,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct LogicalGenerationBudget {
    // Same-turn re-entry after late steering must not reuse generation identities.
    next_generation_ordinal: u32,
    terminal_generation_used: bool,
}

impl LogicalGenerationBudget {
    pub(super) fn has_started_generation(self) -> bool {
        self.next_generation_ordinal != 0
    }

    pub(super) fn take_generation_ordinal(&mut self) -> u32 {
        let ordinal = self.next_generation_ordinal;
        self.next_generation_ordinal = ordinal.saturating_add(1);
        ordinal
    }

    pub(super) fn accepted_user_input(&mut self) {
        self.terminal_generation_used = false;
    }

    /// A repair that its owner allows once per turn brings its own delivery-only request, so
    /// that an earlier repair for another cause does not use it up.
    pub(super) fn grant_repair(&mut self) {
        self.terminal_generation_used = false;
    }

    /// A request refused before dispatch produced no response, so its terminal
    /// admission does not spend the turn's one terminal allowance.
    pub(super) fn release_undispatched(&mut self, admission: LogicalGenerationAdmission) {
        if admission == LogicalGenerationAdmission::Terminal {
            self.terminal_generation_used = false;
        }
    }

    pub(super) fn admit(&mut self, terminal_requested: bool) -> LogicalGenerationAdmission {
        if !terminal_requested {
            self.terminal_generation_used = false;
            return LogicalGenerationAdmission::Regular;
        }
        if std::mem::replace(&mut self.terminal_generation_used, true) {
            LogicalGenerationAdmission::Exhausted
        } else {
            LogicalGenerationAdmission::Terminal
        }
    }

    pub(super) fn can_admit(self, terminal_requested: bool) -> bool {
        !(terminal_requested && self.terminal_generation_used)
    }
}

pub(super) fn generation_budget_blocks_follow_up(
    budget: LogicalGenerationBudget,
    next_generation_request: Option<&GenerationRequestDisposition>,
) -> bool {
    next_generation_request
        .is_some_and(|request| !budget.can_admit(request.terminal_completion_only))
}

pub(super) async fn report_logical_generation_budget_exhausted(
    sess: &Session,
    turn_context: &TurnContext,
    reported: &mut bool,
) {
    if std::mem::replace(reported, true) {
        return;
    }
    emit_status_affecting_turn_error(
        sess,
        turn_context,
        "terminal_response_used",
        "This turn already used its required terminal response. Work is suspended before all requested work completed. Send another message to resume.",
    )
    .await;
}

pub(super) async fn admit_follow_up(
    sess: &Session,
    turn_context: &TurnContext,
    budget: &LogicalGenerationBudget,
    terminal_requested: bool,
    exhaustion_reported: &mut bool,
) -> bool {
    if *exhaustion_reported || !budget.can_admit(terminal_requested) {
        report_logical_generation_budget_exhausted(sess, turn_context, exhaustion_reported).await;
        false
    } else {
        true
    }
}

pub(super) enum GenerationAdmission {
    Admitted {
        generation_request: GenerationRequestDisposition,
        generation_budget_admission: LogicalGenerationAdmission,
    },
    Exhausted,
}

pub(super) async fn admit_generation(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    generation_request: GenerationRequestDisposition,
    logical_generation_budget: &mut LogicalGenerationBudget,
) -> GenerationAdmission {
    let generation_budget_admission =
        logical_generation_budget.admit(generation_request.terminal_completion_only);
    if generation_budget_admission == LogicalGenerationAdmission::Exhausted {
        state.defer_pending_input = true;
        report_logical_generation_budget_exhausted(
            sess.as_ref(),
            turn_context.as_ref(),
            &mut state.generation_budget_error_reported,
        )
        .await;
        return GenerationAdmission::Exhausted;
    }
    GenerationAdmission::Admitted { generation_request, generation_budget_admission }
}
