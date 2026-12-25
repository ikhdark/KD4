//! The SessionTask contract and the result a task returns.

mod background_terminals;
mod compact;
mod failed_turn_agents;
mod history_markers;
mod lifecycle;
mod pending_work;
mod quiescence;
mod regular;
mod startup;
mod terminal_finalization;
mod terminal_outcome;
mod terminal_publication;
mod terminal_records;
mod terminal_result;
mod terminal_schedule;
mod terminal_timing;
mod user_shell;

pub(crate) use pending_work::TasklessTurnStartupGuard;

use std::sync::Arc;

use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::state::TaskKind;
use crate::tools::parallel::required_terminal::RequiredToolTerminal;
use codex_protocol::protocol::TurnAbortReason;

use codex_protocol::error::Result as CodexResult;
pub(crate) use compact::CompactTask;
pub(crate) use regular::RegularTask;
pub(crate) use user_shell::UserShellCommandMode;
pub(crate) use user_shell::UserShellCommandTask;
pub(crate) use user_shell::execute_user_shell_command;
pub(crate) use crate::compact::analytics::emit_compact_metric;
pub(crate) use failed_turn_agents::FailedTurnStops;
pub(crate) use history_markers::InterruptedTurnHistoryMarker;
pub(crate) use history_markers::interrupted_turn_history_marker;
pub(crate) use history_markers::unfinished_turn_history_marker;
pub(crate) use startup::TASK_START_GATE_OPEN;
pub(crate) use startup::TURN_ALREADY_ACTIVE;
pub(crate) use terminal_publication::TERMINAL_EVENTS_ONLY;
pub(crate) use terminal_records::RECORD_NOT_SAVED;
pub(crate) use terminal_records::unsaved_turn_record_warning;
use quiescence::FORCED_INTERRUPTION_TIMEOUT;
use quiescence::WorkerDoneNotifier;
use quiescence::abort_worker_and_wait;
use terminal_outcome::TerminalFinalization;
use terminal_outcome::TurnTerminalOutcome;
use terminal_outcome::WorkerJoinFailure;
use terminal_result::last_message_before_turn_error;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

#[derive(Clone, Debug, Default)]
pub(crate) struct TurnTaskResult {
    pub(crate) stop_cause: Option<codex_protocol::protocol::TurnExecutionStopCause>,
    pub(crate) last_agent_message: Option<String>,
    pub(crate) accepted_final_message: Option<codex_protocol::protocol::AcceptedFinalMessage>,
    pub(crate) surfaced_result: Option<codex_protocol::protocol::SurfacedToolResult>,
    /// Input epoch of an answer reused across the plan-only reconciliation sample.
    pub(crate) reconciled_final_epoch: Option<u64>,
    pub(crate) completion_assessment: Option<codex_protocol::protocol::TurnCompletionAssessment>,
    pub(crate) required_tool_terminal: Option<RequiredToolTerminal>,
    /// Preserve already-accepted pending input for a fresh turn instead of folding it into a
    /// terminal turn that no longer has a model-generation budget.
    pub(crate) defer_pending_input: bool,
}

pub(crate) type SessionTaskResult = CodexResult<TurnTaskResult>;

/// Async task that drives a [`Session`] turn.
///
/// Implementations encapsulate a specific Codex workflow (regular chat,
/// manual compaction, shell commands, etc.). Each task instance is owned by a
/// [`Session`] and executed on a background Tokio task. The trait is
/// intentionally small: implementers identify themselves via
/// [`SessionTask::kind`], perform their work in [`SessionTask::run`], and may
/// publish task-specific results in [`SessionTask::finalize`].
pub(crate) trait SessionTask: Send + Sync + 'static {
    /// Describes the type of work the task performs so the session can
    /// surface it in telemetry and UI.
    fn kind(&self) -> TaskKind;

    /// Whether this task will consume input prepared for a regular model turn.
    fn consumes_initial_turn_input(&self) -> bool {
        self.kind() == TaskKind::Regular
    }

    /// Returns the tracing name for a spawned task span.
    fn span_name(&self) -> &'static str;

    /// Executes the task until completion or cancellation.
    ///
    /// Implementations typically stream protocol events using `session` and
    /// `ctx`, returning an optional final agent message when finished. The
    /// provided `cancellation_token` is cancelled when the session requests an
    /// abort; implementers should watch for it and terminate quickly once it
    /// fires. Returning [`Some`] yields a final message that
    /// [`Session::on_task_finished`] will emit to the client. Returning
    /// [`CodexErr::TurnAborted`] completes the task through the aborted-turn
    /// lifecycle instead.
    fn run(
        self: Arc<Self>,
        session: Arc<Session>,
        ctx: Arc<TurnContext>,
        input: Vec<TurnInput>,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'static, SessionTaskResult>;

    /// Publish or clean up task-specific state after the terminal owner has
    /// quiesced the worker and before the terminal history barrier.
    /// The abort reason, if any, is from the owner that cancelled the worker.
    fn finalize<'a>(
        &'a self,
        _session: &'a Session,
        _ctx: &'a TurnContext,
        _abort_reason: Option<&'a TurnAbortReason>,
    ) -> Option<BoxFuture<'a, ()>> {
        None
    }
}
