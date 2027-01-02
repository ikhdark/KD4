//! Owns how a turn ended, as recorded by the one finalizer that claimed it.

use std::sync::Arc;

use codex_protocol::error::CodexErr;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;

use crate::state::RunningTask;
use crate::state::TurnState;
use crate::state::TurnTerminalCoordinator;
use crate::state::TurnTerminalPermit;
use super::TurnTaskResult;

#[derive(Debug)]
pub(super) enum TurnTerminalOutcome {
    Completed { result: Box<TurnTaskResult> },
    ReturnedError(CodexErr),
    Aborted(TurnAbortReason),
    WorkerJoinFailed(WorkerJoinFailure),
}

impl TurnTerminalOutcome {
    pub(super) fn allows_pending_input_restart(&self, published: Option<&EventMsg>) -> bool {
        // Request-level retries own their bounded retry/backoff policy. Once a
        // turn has failed, recovered input is not permission to retry it. This
        // also covers workers that emit Error and then return Ok (compaction).
        // Preserve the input for explicit admission without creating a timer,
        // holding admission during a sleep, or retrying a finalizer failure.
        matches!(
            self,
            Self::Completed { .. }
                | Self::Aborted(TurnAbortReason::Interrupted)
                | Self::ReturnedError(CodexErr::TurnAborted)
        ) && matches!(
            published,
            Some(EventMsg::TurnComplete(TurnCompleteEvent {
                error: None,
                ..
            })) | Some(EventMsg::TurnAborted(TurnAbortedEvent {
                reason: TurnAbortReason::Interrupted,
                ..
            }))
        )
    }

    /// Whether the task ended at a boundary that leaves pending input to the next turn.
    pub(super) fn left_input_for_next_turn(&self) -> bool {
        matches!(self, Self::Completed { result }
            if result.required_tool_terminal.is_some() || result.defer_pending_input)
    }

    pub(super) fn abort_reason(&self) -> Option<TurnAbortReason> {
        match self {
            Self::Aborted(reason) => Some(reason.clone()),
            Self::ReturnedError(CodexErr::TurnAborted) => Some(TurnAbortReason::Interrupted),
            Self::WorkerJoinFailed(_) => Some(TurnAbortReason::InternalError),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WorkerJoinFailure {
    Cancelled,
    Panicked,
}

pub(super) struct TerminalFinalization {
    pub(super) task: RunningTask,
    pub(super) turn_state: Arc<tokio::sync::Mutex<TurnState>>,
    pub(super) coordinator: Arc<TurnTerminalCoordinator>,
    pub(super) outcome: TurnTerminalOutcome,
    /// Abort reason reported for `outcome`, resolved once when it claimed the
    /// terminal. The tool cancellation cause, history marker and terminal
    /// event all read it, so they cannot disagree.
    pub(super) abort_reason: Option<TurnAbortReason>,
    pub(super) permit: Option<TurnTerminalPermit>,
    pub(super) worker_failure_reported: bool,
    pub(super) worker_error_append_unconfirmed: bool,
    pub(super) selected_terminal_event: Option<EventMsg>,
    pub(super) paired_lifecycle_gap: Option<String>,
    pub(super) published_terminal_event: Option<EventMsg>,
    pub(super) terminal_dispatch_source: Option<EventMsg>,
    pub(super) terminal_dispatch_owner: Option<crate::agent::task_coordinator::TerminalDispatchOwner>,
    pub(super) terminal_post_dispatch_completed: bool,
    pub(super) restart_for_pending_input: bool,
}

impl TerminalFinalization {
    /// Whether the input that nobody read yet outlives this turn. Stop discards the input of the turn
    /// that it ends, but what came during a compaction was meant for the next turn.
    pub(super) fn keeps_pending_input(&self) -> bool {
        !matches!(self.outcome, TurnTerminalOutcome::Aborted(_))
            || (self.task.kind == crate::state::TaskKind::Compact
                && self.abort_reason == Some(TurnAbortReason::Interrupted))
    }
}
