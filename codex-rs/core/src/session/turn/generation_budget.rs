//! Logical-generation admission and spawned-agent context-pressure boundaries.
//!
//! The parent owns sampling and completion; this state distinguishes regular,
//! explicitly terminal and exhausted requests without imposing a generation cap.

use std::sync::Arc;

use crate::session::turn_failure::emit_status_affecting_turn_error;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::GenerationRequestDisposition;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::WarningEvent;

use super::loop_state::TurnLoopState;

// Repetition is established by execution receipts and relevant state, never
// by a generation count. Retain only explicit owner/context terminal fences.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LogicalGenerationAdmission {
    Regular,
    Terminal { forced: bool },
    Exhausted,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct LogicalGenerationBudget {
    // Same-turn re-entry after late steering must not reuse generation
    // identities or restore the spawned agent's compaction allowance.
    next_generation_ordinal: u32,
    context_pressure_events: u32,
    regular_generations_exhausted: bool,
    terminal_generation_used: bool,
    /// A terminal generation refused before dispatch returned the allowance;
    /// its replacement repeats the directive but not the boundary warning.
    terminal_generation_refunded: bool,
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

    /// Counted and remaining events for both the worker notice and the hard limit.
    pub(super) fn subagent_context_pressure(self, turn: &TurnContext) -> Option<(u32, u32)> {
        if !matches!(
            &turn.session_source,
            SessionSource::SubAgent(codex_protocol::protocol::SubAgentSource::ThreadSpawn { .. })
        ) {
            return None;
        }
        let events = self.context_pressure_events;
        Some((events, MAX_SUBAGENT_CONTEXT_PRESSURE_EVENTS.saturating_sub(events)))
    }

    pub(super) fn accepted_user_input(&mut self) {
        if self.regular_generations_exhausted {
            return;
        }
        self.terminal_generation_used = false;
        self.terminal_generation_refunded = false;
    }

    /// A request refused before dispatch produced no response, so its terminal
    /// admission does not spend the turn's one terminal allowance.
    pub(super) fn release_undispatched(&mut self, admission: LogicalGenerationAdmission) {
        if matches!(admission, LogicalGenerationAdmission::Terminal { .. }) {
            self.terminal_generation_used = false;
            self.terminal_generation_refunded = true;
        }
    }

    /// Whether the admission just made replaces a refused terminal generation
    /// whose boundary was already announced. Read once after each admission.
    pub(super) fn take_terminal_refund(&mut self) -> bool {
        std::mem::take(&mut self.terminal_generation_refunded)
    }

    /// The next regular request becomes the one forced final synthesis.
    pub(super) fn exhaust_regular_generations(&mut self) {
        if !self.regular_generations_exhausted {
            // A previous schema/answer repair cannot spend the worker's
            // separate, once-only pressure handback.
            self.terminal_generation_used = false;
            self.terminal_generation_refunded = false;
            self.regular_generations_exhausted = true;
        }
    }

    pub(super) fn is_exhausted(self) -> bool {
        self.regular_generations_exhausted && self.terminal_generation_used
    }

    pub(super) fn has_regular_generation_capacity(self) -> bool {
        !self.regular_generations_exhausted
    }

    pub(super) fn admit(&mut self, terminal_requested: bool) -> LogicalGenerationAdmission {
        if terminal_requested && !self.regular_generations_exhausted {
            if self.terminal_generation_used {
                return LogicalGenerationAdmission::Exhausted;
            }
            self.terminal_generation_used = true;
            return LogicalGenerationAdmission::Terminal { forced: false };
        }
        if !self.regular_generations_exhausted {
            return LogicalGenerationAdmission::Regular;
        }
        if self.terminal_generation_used {
            return LogicalGenerationAdmission::Exhausted;
        }
        self.terminal_generation_used = true;
        LogicalGenerationAdmission::Terminal { forced: true }
    }

    pub(super) fn can_admit(self, terminal_requested: bool) -> bool {
        let mut preview = self;
        preview.admit(terminal_requested) != LogicalGenerationAdmission::Exhausted
    }
}

pub(super) fn generation_budget_blocks_follow_up(
    budget: LogicalGenerationBudget,
    next_generation_request: Option<&GenerationRequestDisposition>,
) -> bool {
    next_generation_request
        .is_some_and(|request| !budget.can_admit(request.terminal_completion_only))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CompletionPendingInputDisposition {
    None,
    Continue,
    Defer,
}

pub(super) fn completion_pending_input_disposition(
    budget: LogicalGenerationBudget,
    has_pending_input: bool,
) -> CompletionPendingInputDisposition {
    if !has_pending_input {
        CompletionPendingInputDisposition::None
    } else if budget.has_regular_generation_capacity() {
        CompletionPendingInputDisposition::Continue
    } else {
        CompletionPendingInputDisposition::Defer
    }
}

/// A spawned agent that fills this many context windows in one turn reports
/// what it covered instead of compacting again; its parent splits the rest.
pub(super) const MAX_SUBAGENT_CONTEXT_PRESSURE_EVENTS: u32 = 2;
pub(super) const HANDOFF_DID_NOT_FIT: &str = concat!(
    "Work incomplete: the final handback did not fit the remaining worker context. ",
    "Resume from retained evidence.",
);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ForcedTerminalReason {
    GenerationBudget,
    SubagentContextBudget,
}

impl ForcedTerminalReason {
    pub(super) fn directive(self) -> &'static str {
        macro_rules! synthesis {
            ($trigger:literal, $detail:literal, $report:literal) => {
                concat!(
                    $trigger,
                    "Work is suspended, not completed. ",
                    $detail,
                    "Do not call tools. ",
                    $report,
                )
            };
        }
        match self {
            Self::GenerationBudget => synthesis!(
                "An explicit terminal boundary requires a final tool-free synthesis. ",
                "",
                "Summarize completed work and truthfully report remaining work, failed validation, running processes, and how to resume."
            ),
            Self::SubagentContextBudget => synthesis!(
                "This spawned agent reached its context budget. ",
                "This is the final tool-free synthesis request. ",
                "Report what you covered, and list the unread files or byte ranges and any unfinished work exactly, so the parent can split the remaining scope."
            ),
        }
    }
}

/// Counts a mid-turn context-pressure event. A spawned agent at its budget
/// gets one forced final synthesis instead of another context window.
pub(super) fn observe_context_pressure_event(
    turn: &TurnContext,
    budget: &mut LogicalGenerationBudget,
) -> bool {
    budget.context_pressure_events = budget.context_pressure_events.saturating_add(1);
    let Some((events, remaining)) = budget.subagent_context_pressure(turn) else {
        return false;
    };
    let reached = remaining == 0;
    let limit = i64::from(MAX_SUBAGENT_CONTEXT_PRESSURE_EVENTS);
    let used = i64::from(events);
    turn.turn_timing_state.record_budget_decisions(
        &turn.model_info.slug, turn.model_context_window(), Some(&turn.sub_id),
        &[crate::turn_timing::BudgetDecision {
            owner: "session.generation_budget",
            budget_id: "subagent_context_pressure",
            kind: "hard",
            boundary: "mid_turn_compaction",
            unit: "compactions",
            default_limit: Some(limit),
            effective: Some(limit),
            hard_limit: Some(limit),
            consumed: Some(used),
            demand: Some(used),
            hit: Some(reached),
            ..Default::default()
        }],
    );
    if reached {
        budget.exhaust_regular_generations();
    }
    reached
}

async fn record_forced_terminal_budget_boundary(
    sess: &Session,
    turn_context: &TurnContext,
    reason: ForcedTerminalReason,
) {
    let message = match reason {
        ForcedTerminalReason::GenerationBudget =>
            "This turn reached an explicit terminal boundary. Work is suspended; the assistant will report completed and unfinished work. Send another message to resume.".to_string(),
        ForcedTerminalReason::SubagentContextBudget => format!(
            "This spawned agent reached its budget of {MAX_SUBAGENT_CONTEXT_PRESSURE_EVENTS} compactions in one turn. It will report what it covered and the unread scope so its parent can split the remaining work."
        ),
    };
    sess.send_event(turn_context, EventMsg::Warning(WarningEvent { message }))
        .await;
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
        /// The request a forced terminal boundary replaced.
        request_before_forced_terminal: Option<GenerationRequestDisposition>,
        budget_forced_terminal: Option<ForcedTerminalReason>,
    },
    Exhausted,
}

pub(super) async fn admit_generation(
    state: &mut TurnLoopState,
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    mut generation_request: GenerationRequestDisposition,
    logical_generation_budget: &mut LogicalGenerationBudget,
) -> GenerationAdmission {
    let generation_budget_admission =
        logical_generation_budget.admit(generation_request.terminal_completion_only);
    let mut request_before_forced_terminal = None;
    let budget_forced_terminal = match generation_budget_admission {
        LogicalGenerationAdmission::Regular => None,
        LogicalGenerationAdmission::Terminal { forced } => {
            if forced {
                request_before_forced_terminal = Some(generation_request.clone());
            }
            generation_request = generation_request.require_terminal_completion();
            forced.then_some(if state.subagent_context_budget_reached {
                ForcedTerminalReason::SubagentContextBudget
            } else {
                ForcedTerminalReason::GenerationBudget
            })
        }
        LogicalGenerationAdmission::Exhausted => {
            state.defer_pending_input = true;
            report_logical_generation_budget_exhausted(
                sess.as_ref(),
                turn_context.as_ref(),
                &mut state.generation_budget_error_reported,
            )
            .await;
            return GenerationAdmission::Exhausted;
        }
    };
    // A replacement for a refused terminal generation keeps its directive;
    // the boundary warning was already sent.
    let replaces_refused_terminal = logical_generation_budget.take_terminal_refund();
    if let Some(reason) = budget_forced_terminal
        && !replaces_refused_terminal
    {
        record_forced_terminal_budget_boundary(
            sess.as_ref(),
            turn_context.as_ref(),
            reason,
        )
        .await;
    }
    GenerationAdmission::Admitted {
        generation_request,
        generation_budget_admission,
        request_before_forced_terminal,
        budget_forced_terminal,
    }
}
