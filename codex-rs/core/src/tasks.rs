mod compact;
mod failed_turn_agents;
mod lifecycle;
mod pending_work;
mod regular;
mod review;
mod startup;
mod terminal_finalization;
mod terminal_publication;
mod terminal_schedule;
mod user_shell;

pub(crate) use pending_work::TasklessTurnStartupGuard;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::context::ContextualUserFragment;
use crate::agent::control::FollowupTurn;
use crate::codex_thread::BackgroundTerminalInfo;
use crate::config::Config;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::state::RunningTask;
use crate::state::TaskKind;
use crate::state::TurnState;
use crate::state::TurnTerminalCoordinator;
use crate::state::TurnTerminalPermit;
use crate::tools::context::RequiredToolTerminal;
use codex_otel::SessionTelemetry;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ContentItem;
pub(crate) use compact::CompactTask;
pub(crate) use regular::RegularTask;
pub(crate) use review::ReviewTask;
pub(crate) use user_shell::UserShellCommandMode;
pub(crate) use user_shell::UserShellCommandTask;
pub(crate) use user_shell::execute_user_shell_command;

const GRACEFUL_INTERRUPTION_MARGIN: Duration = Duration::from_millis(250);
const GRACEFUL_INTERRUPTION_TIMEOUT: Duration =
    crate::tools::parallel::TOOL_RUNTIME_CLEANUP_DEADLINE
        .saturating_add(GRACEFUL_INTERRUPTION_MARGIN);
const FORCED_INTERRUPTION_TIMEOUT: Duration = Duration::from_secs(1);
const TASK_COMPACT_METRIC: &str = "codex.task.compact";

/// Unsettled targets in failed-turn order; an in-flight entry is owned by a Stop.
pub(crate) type FailedTurnStops = indexmap::IndexMap<String, FailedTurnStop>;

pub(crate) struct FailedTurnStop {
    in_flight: bool,
    followup_owner: Arc<FollowupTurn>,
    include_spawn_branch: bool,
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InterruptedTurnHistoryMarker {
    Disabled,
    Developer,
}

impl InterruptedTurnHistoryMarker {
    pub(crate) fn from_config(config: &Config) -> Self {
        if config.agent_interrupt_message_enabled {
            Self::Developer
        } else {
            Self::Disabled
        }
    }
}

/// Synthetic boundary for a snapshot copied mid-turn.
pub(crate) fn interrupted_turn_history_marker(
    marker: InterruptedTurnHistoryMarker,
) -> Option<ResponseItem> {
    turn_boundary_history_marker(
        marker,
        "This fork copied a turn in progress. The boundary does not mean the source stopped or the user interrupted it. Reconcile uncertain effects with the owner before continuing; do not duplicate live work or reuse source process handles.",
    )
}

/// Marker for a resumed rollout whose last turn recorded neither a completion
/// nor an interruption. Preserve the recorded evidence without inventing a
/// user interruption or claiming that no work occurred.
pub(crate) fn unfinished_turn_history_marker(
    marker: InterruptedTurnHistoryMarker,
    tool_calls: usize,
    tool_results: usize,
) -> Option<ResponseItem> {
    let guidance = crate::context::TurnAborted::unfinished_guidance(tool_calls, tool_results);
    turn_boundary_history_marker(marker, &guidance)
}

fn turn_boundary_history_marker(
    marker: InterruptedTurnHistoryMarker,
    developer_guidance: &str,
) -> Option<ResponseItem> {
    match marker {
        InterruptedTurnHistoryMarker::Disabled => None,
        InterruptedTurnHistoryMarker::Developer => {
            let marker = crate::context::TurnAborted::new(developer_guidance);
            Some(ResponseItem::Message {
                id: None,
                role: "developer".to_string(),
                content: vec![ContentItem::InputText {
                    text: marker.render(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            })
        }
    }
}

/// A turn whose record could not be saved still happened; only crash-safe
/// resumption of its final state is in doubt. Name the turn so diagnostics
/// cannot be mistaken for the persistence outcome of a queued successor.
pub(crate) fn unsaved_turn_record_warning(turn_id: &str, unsaved: &str) -> String {
    format!(
        "Turn {turn_id} ended, but its record was not durably saved: {unsaved}. Its effects stand; resuming this thread after a crash or restart may not show that turn's final state."
    )
}

/// The last assistant message, commentary included, that this turn recorded,
/// followed by a note naming the error that ended the turn.
fn last_message_before_turn_error(
    history: &[ResponseItem],
    turn_id: &str,
    error: &str,
) -> Option<String> {
    let message = history
        .iter()
        .rev()
        .filter(|item| item.turn_id() == Some(turn_id))
        .find_map(|item| {
            crate::stream_events_utils::last_assistant_message_from_item(item)
        })?;
    let error = error.trim().trim_end_matches('.');
    Some(format!(
        "{message}\n\n(This turn ended on an error before its final answer: {error}. Send a message to resume.)"
    ))
}


pub(crate) fn emit_compact_metric(
    session_telemetry: &SessionTelemetry,
    manual: bool,
) {
    session_telemetry.counter(
        TASK_COMPACT_METRIC,
        /*inc*/ 1,
        &[("type", "remote_v2"), ("manual", bool_tag(manual))],
    );
}

fn bool_tag(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

/// Async task that drives a [`Session`] turn.
///
/// Implementations encapsulate a specific Codex workflow (regular chat,
/// reviews, ghost snapshots, etc.). Each task instance is owned by a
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

#[derive(Debug)]
enum TurnTerminalOutcome {
    Completed { result: Box<TurnTaskResult> },
    ReturnedError(CodexErr),
    Aborted(TurnAbortReason),
    WorkerJoinFailed(WorkerJoinFailure),
}

impl TurnTerminalOutcome {
    fn allows_pending_input_restart(&self, published: Option<&EventMsg>) -> bool {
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

    fn abort_reason(&self) -> Option<TurnAbortReason> {
        match self {
            Self::Aborted(reason) => Some(reason.clone()),
            Self::ReturnedError(CodexErr::TurnAborted) => Some(TurnAbortReason::Interrupted),
            Self::WorkerJoinFailed(_) => Some(TurnAbortReason::InternalError),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WorkerJoinFailure {
    Cancelled,
    Panicked,
}

struct TerminalFinalization {
    task: RunningTask,
    turn_state: Arc<tokio::sync::Mutex<TurnState>>,
    coordinator: Arc<TurnTerminalCoordinator>,
    outcome: TurnTerminalOutcome,
    /// Abort reason reported for `outcome`, resolved once when it claimed the
    /// terminal. The tool cancellation cause, history marker, lifecycle
    /// observers and terminal event all read it, so they cannot disagree.
    abort_reason: Option<TurnAbortReason>,
    permit: Option<TurnTerminalPermit>,
    worker_failure_reported: bool,
    worker_error_append_unconfirmed: bool,
    selected_terminal_event: Option<EventMsg>,
    paired_lifecycle_gap: Option<String>,
    published_terminal_event: Option<EventMsg>,
    terminal_dispatch_source: Option<EventMsg>,
    terminal_dispatch_owner: Option<crate::agent::task_coordinator::TerminalDispatchOwner>,
    terminal_post_dispatch_completed: bool,
    terminal_lifecycle_dispatched: bool,
    restart_for_pending_input: bool,
}

struct WorkerDoneNotifier {
    notify: Arc<Notify>,
    worker_done: Arc<AtomicBool>,
}

impl Drop for WorkerDoneNotifier {
    fn drop(&mut self) {
        self.worker_done.store(true, Ordering::Release);
        self.notify.notify_waiters();
        self.notify.notify_one();
    }
}

async fn wait_for_worker_done(done: &Notify, worker_done: &AtomicBool) {
    loop {
        let notified = done.notified();
        if worker_done.load(Ordering::Acquire) {
            return;
        }
        notified.await;
    }
}

async fn abort_worker_and_wait(task: &RunningTask) {
    task.worker_abort_handle.abort();
    if tokio::time::timeout(
        FORCED_INTERRUPTION_TIMEOUT,
        wait_for_worker_done(&task.done, &task.worker_done),
    )
    .await
    .is_err()
    {
        // Tokio cannot interrupt synchronous code. Tool admission is already
        // sealed, so this worker must not hold terminal publication hostage.
        warn!(turn_id = %task.turn_context.sub_id, "turn worker has not stopped after forced cancellation");
    }
}

async fn drain_auxiliary_tasks(tasks: &mut tokio::task::JoinSet<()>) {
    while let Some(result) = tasks.join_next().await {
        if let Err(err) = result
            && !err.is_cancelled()
        {
            warn!(%err, "turn auxiliary task failed while terminalizing");
        }
    }
}

async fn wait_for_turn_tasks(task: &mut RunningTask, wait_for_worker: bool) {
    let done = &task.done;
    let worker_done = &task.worker_done;
    tokio::join!(
        async {
            if wait_for_worker {
                wait_for_worker_done(done, worker_done).await;
            }
        },
        drain_auxiliary_tasks(&mut task.auxiliary_tasks),
    );
}

async fn quiesce_turn_tasks(task: &mut RunningTask, wait_for_worker: bool) {
    task.auxiliary_cancellation_token.cancel();
    if tokio::time::timeout(
        GRACEFUL_INTERRUPTION_TIMEOUT,
        wait_for_turn_tasks(task, wait_for_worker),
    )
    .await
    .is_ok()
    {
        return;
    }

    // Both owners cross the same deadline. Send every needed abort before
    // waiting for any forced confirmation; accounting and persistence follow.
    let force_worker = wait_for_worker && !task.worker_done.load(Ordering::Acquire);
    if force_worker {
        task.turn_context.paired_lifecycle().seal();
        task.worker_abort_handle.abort();
    }
    if !task.auxiliary_tasks.is_empty() {
        task.auxiliary_tasks.abort_all();
    }
    let forced_deadline = tokio::time::Instant::now() + FORCED_INTERRUPTION_TIMEOUT;

    if force_worker {
        warn!(
            "task {} didn't complete gracefully after {}ms",
            task.turn_context.sub_id,
            GRACEFUL_INTERRUPTION_TIMEOUT.as_millis()
        );
    }
    if tokio::time::timeout_at(forced_deadline, wait_for_turn_tasks(task, wait_for_worker))
        .await
        .is_err()
    {
        // Tokio cannot interrupt synchronous code. Tool admission is already
        // sealed, so unconfirmed shutdown must not hold terminalization hostage.
        if wait_for_worker && !task.worker_done.load(Ordering::Acquire) {
            warn!(turn_id = %task.turn_context.sub_id, "turn worker has not stopped after forced cancellation");
        }
        if !task.auxiliary_tasks.is_empty() {
            warn!(turn_id = %task.turn_context.sub_id, "turn auxiliary tasks have not stopped after forced cancellation");
        }
    }
}

impl Session {
    pub(crate) async fn begin_shutdown(&self) {
        // Fence starts before observing an admitted transaction's permit. A
        // rollback may own that permit long after its caller stops waiting.
        self.services.agent_control.registry().resource_locks.fence_session(self);
        let Ok(_task_start_permit) = self.task_start_gate.acquire().await else {
            unreachable!("session-owned task-start semaphore is never closed");
        };
    }

    pub(crate) async fn close_unified_exec_processes(&self) -> Result<(), String> {
        self.services.unified_exec_manager.terminate_all_processes().await
    }

    pub(crate) async fn list_background_terminals(&self) -> Vec<BackgroundTerminalInfo> {
        self.services.unified_exec_manager.list_processes().await
    }

    pub(crate) async fn terminate_background_terminal(&self, process_id: u32) -> bool {
        self.services
            .unified_exec_manager
            .terminate_process(process_id)
            .await
    }
}

