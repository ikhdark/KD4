mod compact;
mod lifecycle;
mod regular;
mod review;
mod user_shell;

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::FutureExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use tokio::sync::Notify;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::Span;
use tracing::field;
use tracing::info_span;
use tracing::trace;
use tracing::trace_span;
use tracing::warn;

use crate::agent::AgentRegistry;
use crate::agent::control::FollowupTurn;
use crate::agent::control::FollowupWake;
use crate::agent::task_coordinator::UnscopedFollowupWake;
use crate::codex_thread::BackgroundTerminalInfo;
use crate::config::Config;
use crate::context::ContextualUserFragment;
use crate::hook_runtime::run_turn_interrupt_hooks;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::state::ActiveTurn;
use crate::state::RunningTask;
use crate::state::TaskKind;
use crate::state::TurnState;
use crate::state::TurnTerminalCoordinator;
use crate::state::TurnTerminalPermit;
use crate::tools::context::RequiredToolTerminal;
use codex_analytics::TurnProfileFact;
use codex_analytics::TurnTokenUsageFact;
use codex_code_mode::CancellationCause;
use codex_otel::SessionTelemetry;
use codex_otel::TURN_E2E_DURATION_METRIC;
use codex_otel::TURN_TOKEN_USAGE_METRIC;
use codex_otel::TURN_TOOL_CALL_METRIC;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::protocol::WarningEvent;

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

/// Only a confirmed Stop consumes its exact target. Drop releases the claim
/// after cancellation, discovery failure or unconfirmed interrupt delivery.
struct FailedTurnStopClaim<'a> {
    remembered: &'a std::sync::Mutex<FailedTurnStops>,
    turn_id: &'a str,
    needs_retry: bool,
    include_spawn_branch: bool,
}

impl Drop for FailedTurnStopClaim<'_> {
    fn drop(&mut self) {
        let mut targets = self
            .remembered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(target) = targets.get_mut(self.turn_id) else {
            return;
        };
        if self.needs_retry || (target.include_spawn_branch && !self.include_spawn_branch) {
            target.in_flight = false;
        } else {
            targets.shift_remove(self.turn_id);
        }
    }
}

/// Bounded, caller-owned fanout. All attempts share the original deadline,
/// including children waiting for a fanout slot. Identity order is stable.
async fn collect_failed_turn_interrupts<F: Future<Output = &'static str>>(
    mut children: Vec<codex_protocol::ThreadId>,
    deadline: tokio::time::Instant,
    interrupt: impl Fn(codex_protocol::ThreadId) -> F,
) -> Vec<(codex_protocol::ThreadId, &'static str)> {
    children.sort_unstable_by_key(ToString::to_string);
    children.dedup();
    let mut outcomes = futures::stream::iter(children.into_iter().map(|id| {
        let interrupt = &interrupt;
        async move {
            let outcome = if tokio::time::Instant::now() >= deadline {
                "not_attempted_before_deadline"
            } else {
                tokio::time::timeout_at(deadline, interrupt(id))
                    .await
                    .unwrap_or("timed_out")
            };
            (id, outcome)
        }
    }))
    .buffer_unordered(16)
    .collect::<Vec<_>>()
    .await;
    outcomes.sort_unstable_by_key(|(id, _)| id.to_string());
    outcomes
}

/// Failures after which a turn's agents are still interrupted: the turn
/// worker itself broke, the sandbox failed, or the provider refused the
/// request. A refused request also carries policy refusals (`invalid_prompt`,
/// `bio_policy`, `content_policy_violation`) that this client cannot tell
/// apart from other rejected requests. Every other failure leaves them running.
fn failed_turn_stops_agents(error: &ErrorEvent, outcome: &TurnTerminalOutcome) -> bool {
    matches!(outcome, TurnTerminalOutcome::WorkerJoinFailed(_))
        || matches!(
            error.codex_error_info,
            Some(
                CodexErrorInfo::CyberPolicy
                    | CodexErrorInfo::SandboxError
                    | CodexErrorInfo::BadRequest
            )
        )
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
    ContextualUser,
    Developer,
}

impl InterruptedTurnHistoryMarker {
    pub(crate) fn from_config_and_version(
        config: &Config,
        multi_agent_version: MultiAgentVersion,
    ) -> Self {
        if !config.agent_interrupt_message_enabled {
            return Self::Disabled;
        }
        if multi_agent_version == MultiAgentVersion::V2 {
            Self::Developer
        } else {
            Self::ContextualUser
        }
    }
}

/// Shared model-visible marker used by both the real interrupt path and
/// interrupted fork snapshots.
pub(crate) fn interrupted_turn_history_marker(
    marker: InterruptedTurnHistoryMarker,
) -> Option<ResponseItem> {
    turn_boundary_history_marker(
        marker,
        crate::context::TurnAborted::INTERRUPTED_GUIDANCE,
        crate::context::TurnAborted::INTERRUPTED_DEVELOPER_GUIDANCE,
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
    turn_boundary_history_marker(marker, &guidance, &guidance)
}

fn turn_boundary_history_marker(
    marker: InterruptedTurnHistoryMarker,
    user_guidance: &str,
    developer_guidance: &str,
) -> Option<ResponseItem> {
    match marker {
        InterruptedTurnHistoryMarker::Disabled => None,
        InterruptedTurnHistoryMarker::ContextualUser => Some(ContextualUserFragment::into(
            crate::context::TurnAborted::new(user_guidance),
        )),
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
    plan_mode: bool,
    error: &str,
) -> Option<String> {
    let message = history
        .iter()
        .rev()
        .filter(|item| item.turn_id() == Some(turn_id))
        .find_map(|item| {
            crate::stream_events_utils::last_assistant_message_from_item(item, plan_mode)
        })?;
    let error = error.trim().trim_end_matches('.');
    Some(format!(
        "{message}\n\n(This turn ended on an error before its final answer: {error}. Send a message to resume.)"
    ))
}


pub(crate) fn emit_compact_metric(
    session_telemetry: &SessionTelemetry,
    compact_type: &'static str,
    manual: bool,
) {
    session_telemetry.counter(
        TASK_COMPACT_METRIC,
        /*inc*/ 1,
        &[("type", compact_type), ("manual", bool_tag(manual))],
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

enum TerminalSchedule {
    Started(Arc<TurnTerminalCoordinator>),
    AlreadyRunning(Arc<TurnTerminalCoordinator>),
    StartupInterrupted,
    NotFound,
}

#[derive(Clone, Copy)]
enum OwnedInterrupt<'a> {
    Followup(&'a Arc<FollowupWake>),
    SpawnBranch { registry: &'a AgentRegistry, root: codex_protocol::ThreadId },
}

impl TerminalSchedule {
    fn coordinator(&self) -> Option<&Arc<TurnTerminalCoordinator>> {
        match self {
            Self::Started(coordinator) | Self::AlreadyRunning(coordinator) => Some(coordinator),
            Self::StartupInterrupted | Self::NotFound => None,
        }
    }

    fn matched(&self) -> bool {
        !matches!(self, Self::NotFound)
    }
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

pub(crate) struct TasklessTurnStartupGuard {
    session: Arc<Session>,
    turn_state: Arc<tokio::sync::Mutex<TurnState>>,
    armed: bool,
}

impl TasklessTurnStartupGuard {
    pub(crate) fn new(
        session: &Arc<Session>,
        turn_state: Arc<tokio::sync::Mutex<TurnState>>,
    ) -> Self {
        Self {
            session: Arc::clone(session),
            turn_state,
            armed: true,
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TasklessTurnStartupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let session = Arc::clone(&self.session);
        let turn_state = Arc::clone(&self.turn_state);
        self.session.terminal_tasks.spawn(async move {
            session
                .recover_cancelled_taskless_placeholder(&turn_state)
                .await;
        });
    }
}

impl Session {
    pub async fn spawn_task<T: SessionTask>(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        input: Vec<TurnInput>,
        task: T,
    ) {
        let turn_id = turn_context.sub_id.clone();
        if let Err(error) = self
            .spawn_replacing_task(turn_context, input, task, /*manual_compact*/ None)
            .await
        {
            // The execution guard reports its own protocol error. Record
            // rejection here without double-publishing that event.
            tracing::warn!(%error, %turn_id, "session task was not admitted");
        }
    }


    pub(crate) async fn spawn_replacing_task<T: SessionTask>(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        input: Vec<TurnInput>,
        task: T,
        manual_compact: Option<&crate::session::ManualCompactAdmission>,
    ) -> CodexResult<()> {
        let Ok(task_start_permit) = self.task_start_gate.acquire().await else {
            unreachable!("session-owned task-start semaphore is never closed");
        };
        // Claim the compaction before the first irreversible replacement effect.
        // Stop either revokes a queued compaction or joins this dispatch under
        // the task-start gate and targets exactly the installed turn.
        if manual_compact.is_some_and(|admission| !admission.install()) {
            return Err(CodexErr::TurnAborted);
        }
        self.abort_all_tasks(TurnAbortReason::Replaced).await;
        self.clear_connector_selection().await;
        self.start_task_locked(
            &task_start_permit,
            /*reservation*/ None,
            turn_context,
            input,
            task,
            /*pending_work_start*/ false,
        )
        .await
    }

    pub(crate) async fn start_task_with_admission<T: SessionTask>(
        self: &Arc<Self>,
        task_start_permit: &tokio::sync::SemaphorePermit<'_>,
        turn_context: Arc<TurnContext>,
        input: Vec<TurnInput>,
        task: T,
    ) -> CodexResult<()> {
        self.start_task_locked(
            task_start_permit,
            /*reservation*/ None,
            turn_context,
            input,
            task,
            /*pending_work_start*/ false,
        )
        .await
    }

    /// Installs a task only into the taskless reservation its caller published.
    /// Interrupt or shutdown can clear that placeholder while the caller awaits
    /// turn-context construction; startup must then fail instead of creating a
    /// new reservation for work the interrupt already returned to the queue.
    pub(crate) async fn start_reserved_task_with_admission<T: SessionTask>(
        self: &Arc<Self>,
        task_start_permit: &tokio::sync::SemaphorePermit<'_>,
        reservation: &Arc<tokio::sync::Mutex<TurnState>>,
        turn_context: Arc<TurnContext>,
        input: Vec<TurnInput>,
        task: T,
    ) -> CodexResult<()> {
        self.start_task_locked(
            task_start_permit,
            Some(reservation),
            turn_context,
            input,
            task,
            /*pending_work_start*/ false,
        )
        .await
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Reservation validation, initial-input ownership and validation publication stay atomic with task installation"
    )]
    async fn start_task_locked<T: SessionTask>(
        self: &Arc<Self>,
        _task_start_permit: &tokio::sync::SemaphorePermit<'_>,
        reservation: Option<&Arc<tokio::sync::Mutex<TurnState>>>,
        mut turn_context: Arc<TurnContext>,
        input: Vec<TurnInput>,
        task: T,
        pending_work_start: bool,
    ) -> CodexResult<()> {
        let explicit_input = !input.is_empty();
        let start_fence = input
            .iter()
            .find_map(TurnInput::start_fence)
            .map(|fence| fence.cancellation.clone());
        let turn_state = {
            let mut active_turn = self.active_turn.lock().await;
            match active_turn.as_ref() {
                Some(active_turn)
                    if active_turn.task.is_some() || active_turn.terminal.is_some() =>
                {
                    return Err(CodexErr::InvalidRequest(
                        "a turn is already active".to_string(),
                    ));
                }
                Some(active_turn)
                    if reservation.is_none_or(|reservation| {
                        Arc::ptr_eq(&active_turn.turn_state, reservation)
                    }) =>
                {
                    Arc::clone(&active_turn.turn_state)
                }
                None if reservation.is_none() => {
                    Arc::clone(&active_turn.insert(ActiveTurn::default()).turn_state)
                }
                // The caller's reservation was cleared or replaced before startup
                // reached installation. Never recreate it here.
                _ => {
                    drop(active_turn);
                    if let Some(reservation) = reservation {
                        self.recover_cancelled_taskless_placeholder(reservation)
                            .await;
                    }
                    return Err(CodexErr::Fatal(
                        "turn start reservation was lost before task installation".to_string(),
                    ));
                }
            }
        };
        let mut startup_guard = TasklessTurnStartupGuard::new(self, Arc::clone(&turn_state));
        if self.terminal_interaction_pending.load(Ordering::Acquire)
            || self
                .shutting_down
                .load(std::sync::atomic::Ordering::Acquire)
        {
            self.recover_cancelled_taskless_placeholder(&turn_state)
                .await;
            startup_guard.disarm();
            return Err(CodexErr::InvalidRequest(
                "the thread is shutting down".to_string(),
            ));
        }
        let agent_execution_guard = match self.services.agent_control.execution_guard_for_task(
            self.thread_id,
            &turn_context.sub_id,
            turn_context.multi_agent_version,
            &turn_context.session_source,
        ) {
            Ok(guard) => guard,
            Err(err) => {
                self.recover_cancelled_taskless_placeholder(&turn_state)
                    .await;
                startup_guard.disarm();
                self.send_event(
                    turn_context.as_ref(),
                    EventMsg::Error(err.to_error_event(None)),
                )
                .await;
                return Err(err);
            }
        };
        let task: Arc<dyn SessionTask> = Arc::new(task);
        let task_kind = task.kind();
        let span_name = task.span_name();
        let turn_started_at_unix_ms = turn_context.turn_timing_state.mark_turn_started();
        turn_context.turn_timing_state.bind_runtime_observations(
            &self.thread_id.to_string(), &turn_context.sub_id);
        turn_context
            .turn_metadata_state
            .set_turn_started_at_unix_ms(turn_started_at_unix_ms);
        let token_usage_at_turn_start = self.total_token_usage().await.unwrap_or_default();

        let cancellation_token = CancellationToken::new();
        let auxiliary_cancellation_token = cancellation_token.child_token();
        let done = Arc::new(Notify::new());
        let worker_done = Arc::new(AtomicBool::new(false));
        let terminal = TurnTerminalCoordinator::new_with_tool_call_acceptance(
            turn_context.sub_id.clone(),
            Arc::clone(&turn_context.tool_call_acceptance),
        );

        let regular = task.consumes_initial_turn_input();
        let child = turn_context.session_source.is_non_root_agent();
        let Some(selected) = self.input_queue
            .transfer_pending_input_to_turn_state(
                &self.active_turn,
                &turn_state,
                pending_work_start,
                /*select_validation_origin*/ pending_work_start && regular && child,
            )
            .await
        else {
            self.recover_cancelled_taskless_placeholder(&turn_state)
                .await;
            startup_guard.disarm();
            return Err(CodexErr::Fatal(
                "turn start reservation was lost before task installation".to_string(),
            ));
        };
        // The queue snapshot may have lost its sole wake after reservation.
        // Roll back the taskless owner, keeping every admitted input available.
        if pending_work_start && !selected.has_start_work {
            self.recover_cancelled_taskless_placeholder(&turn_state).await;
            startup_guard.disarm();
            return Err(CodexErr::TurnAborted);
        }
        // Root lookup must not hold the child's active-turn or queue locks.
        // If cancellation removes the reservation during lookup, the final
        // identity check below drops this provisional context without a write.
        let rebind = self
            .rebind_selected_start_validation(&mut turn_context, selected.validation_origin.as_ref())
            .await?;
        // The selected envelope owns both wake and validation provenance. A
        // replacement attempt may use neither. Keep the exact binding through
        // installation; turn preparation rechecks it before polling the model.
        let typed_followup = if let Some(mail) = selected.tool_followup_mail.as_ref() {
            let coordinator = self.services.agent_control.task_coordinator();
            let qualification = match mail.typed_followup {
                Some(attempt) => coordinator
                    .lock_active_typed_followup(attempt, &mail.recipient, self.thread_id)
                    .await
                    .map(|active| {
                        let stale = active.is_none();
                        (active, stale)
                    }),
                None => coordinator
                    .receiver_has_typed_binding(&mail.recipient, self.thread_id)
                    .await
                    .map(|typed| (None, typed)),
            }.map_err(std::io::Error::other);
            match qualification {
                Ok((active, false)) => {
                    if active.is_none() {
                        turn_context.extension_data.get_or_init(|| UnscopedFollowupWake);
                    }
                    active
                }
                checked => {
                    let result = match checked {
                        Ok((_, true)) => self.discard_stale_followup(mail).await,
                        Err(error) => Err(error),
                        Ok((_, false)) => unreachable!(),
                    };
                    self.recover_cancelled_taskless_placeholder(&turn_state).await;
                    startup_guard.disarm();
                    result?;
                    // Let pending-work scheduling select the next valid wake.
                    return Err(CodexErr::TurnAborted);
                }
            }
        } else {
            None
        };
        let publish_validation = rebind
            || (regular && !child && explicit_input
                && turn_context.validation_root_turn
                    == (self.thread_id.to_string(), turn_context.sub_id.clone()));
        let start_tx = {
            let mut active = self.active_turn.lock().await;
            let reservation_is_current = active.as_ref().is_some_and(|turn| {
                turn.task.is_none()
                    && turn.terminal.is_none()
                    && Arc::ptr_eq(&turn.turn_state, &turn_state)
                    && !self.terminal_interaction_pending.load(Ordering::Acquire)
                    && !self
                        .shutting_down
                        .load(std::sync::atomic::Ordering::Acquire)
            });
            'install: {
                if !reservation_is_current {
                    break 'install Err(CodexErr::Fatal(
                        "turn start reservation was lost before task installation".into(),
                    ));
                }
                let Some(turn) = active.as_mut() else {
                    unreachable!("validated taskless turn reservation must remain present");
                };
                let done_clone = Arc::clone(&done);
                let worker_done_clone = Arc::clone(&worker_done);
                let session = Arc::clone(self);
                let ctx = Arc::clone(&turn_context);
                let task_for_run = Arc::clone(&task);
                let task_input = if regular {
                    self.input_queue
                        .prepare_initial_input(&turn.turn_state, input)
                        .await
                } else {
                    input
                };
                // Take session state last; no queue locks or cross-session
                // lookup occur while it is held. Publish after both task slots
                // are installed and before the worker can observe the context.
                let commit_validation = if publish_validation {
                    Some(self.lock_turn_start_validation().await)
                } else {
                    None
                };
                if start_fence.as_ref().is_some_and(CancellationToken::is_cancelled) {
                    break 'install Err(CodexErr::TurnAborted);
                }
                if self.shutting_down.load(Ordering::Acquire) {
                    break 'install Err(CodexErr::InvalidRequest("the thread is shutting down".into()));
                }
                // Last check after every await: a revoked wake cannot install
                // a worker or publish speculative validation. A winning
                // installation publishes its exact association before unlock.
                let _wake_install = if let Some(wake) = selected.followup_wake.as_ref() {
                    let Some(guard) = wake.install(&turn_context.sub_id) else {
                        break 'install Err(CodexErr::TurnAborted);
                    };
                    turn_context.bind_incoming_followup(Arc::clone(wake));
                    Some(guard)
                } else {
                    None
                };
                if let Some(active) = typed_followup.as_ref() {
                    turn_context.agent_task_binding.get_or_init(|| Some(active.binding.clone()));
                }
                let task_cancellation_token = cancellation_token.child_token();
                let lifecycle_token_usage = token_usage_at_turn_start.clone();
                let (start_tx, start_rx) = oneshot::channel::<()>();
                // Task-owned turn spans keep a core-owned span open for the
                // full task lifecycle after the submission dispatch span ends.
                let reasoning_effort = turn_context.effective_reasoning_effort_for_tracing();
                let task_span = info_span!(
                    "turn",
                    otel.name = span_name,
                    thread.id = %self.thread_id,
                    turn.id = %turn_context.sub_id,
                    model = %turn_context.model_info.slug,
                    codex.turn.reasoning_effort = %reasoning_effort,
                    codex.turn.token_usage.input_tokens = field::Empty,
                    codex.turn.token_usage.cached_input_tokens = field::Empty,
                    codex.turn.token_usage.non_cached_input_tokens = field::Empty,
                    codex.turn.token_usage.output_tokens = field::Empty,
                    codex.turn.token_usage.reasoning_output_tokens = field::Empty,
                    codex.turn.token_usage.total_tokens = field::Empty,
                );
                // Capture the notifier before spawn: abort can drop the future
                // before it has ever been polled.
                let done_notifier = WorkerDoneNotifier {
                    notify: done_clone,
                    worker_done: worker_done_clone,
                };
                let worker_handle = tokio::spawn(
                    async move {
                        let _done_notifier = done_notifier;
                        // Do not let a fast worker finish before its RunningTask and terminal
                        // coordinator are visible under the active-turn lock.
                        let _ = start_rx.await;
                        ctx.turn_timing_state.mark_turn_worker_started();
                        session
                            .emit_turn_start_lifecycle(ctx.as_ref(), &lifecycle_token_usage)
                            .await;
                        task_for_run
                            .run(
                                session,
                                ctx,
                                task_input,
                                task_cancellation_token.child_token(),
                            )
                            .instrument(trace_span!("session_task.run"))
                            .await
                    }
                    .instrument(task_span.clone()),
                );
                let worker_abort_handle = worker_handle.abort_handle();
                let supervisor_session = Arc::clone(self);
                let supervisor_turn_id = turn_context.sub_id.clone();
                let usage_telemetry = turn_context.session_telemetry.clone();
                if !regular {
                    self.services.agent_control.task_coordinator()
                        .begin_task_usage(self.thread_id, &turn_context);
                }
                let supervisor_handle = tokio::spawn(
                    async move {
                        supervisor_session
                            .on_task_finished(&supervisor_turn_id, worker_handle.await)
                            .await;
                        supervisor_session.services.agent_control.task_coordinator()
                            .finish_task_usage(
                                supervisor_session.thread_id, &supervisor_turn_id,
                                /*worker_stopped*/ true, &usage_telemetry,
                            ).await;
                    }
                    .instrument(task_span.clone()),
                );
                // The supervisor owns terminal publication; dropping its handle
                // detaches it while worker cancellation remains explicit below.
                drop(supervisor_handle);
                let running_task = RunningTask {
                    done,
                    worker_done,
                    kind: task_kind,
                    task,
                    cancellation_token,
                    auxiliary_cancellation_token,
                    auxiliary_tasks: tokio::task::JoinSet::new(),
                    worker_abort_handle,
                    task_span,
                    turn_context: Arc::clone(&turn_context),
                    _agent_execution_guard: agent_execution_guard,
                };
                turn.task = Some(running_task);
                turn.terminal = Some(terminal);
                if let Some(commit_validation) = commit_validation {
                    commit_validation(&turn_context);
                }
                Ok(start_tx)
            }
        };
        drop(typed_followup);
        let start_tx = match start_tx {
            Ok(start_tx) => start_tx,
            Err(error) => {
                self.recover_cancelled_taskless_placeholder(&turn_state).await;
                startup_guard.disarm();
                return Err(error);
            }
        };
        startup_guard.disarm();
        if explicit_input {
            self.session_start_suspended.store(false, Ordering::Release);
        }
        let _ = start_tx.send(());
        Ok(())
    }

    pub(crate) async fn spawn_active_turn_auxiliary<F, Fut>(&self, start: F) -> bool
    where
        F: FnOnce(Arc<TurnContext>, CancellationToken) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let mut active_turn = self.active_turn.lock().await;
        let Some(task) = active_turn
            .as_mut()
            .and_then(|active_turn| active_turn.task.as_mut())
        else {
            return false;
        };
        let turn_context = Arc::clone(&task.turn_context);
        let cancellation_token = task.auxiliary_cancellation_token.child_token();
        task.auxiliary_tasks
            .spawn(start(turn_context, cancellation_token));
        true
    }

    pub(crate) async fn clear_taskless_placeholder(
        self: &Arc<Self>,
        expected_turn_state: &Arc<tokio::sync::Mutex<TurnState>>,
    ) {
        self.recover_cancelled_taskless_placeholder(expected_turn_state)
            .await;
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "taskless placeholder identity and pending input extraction must remain atomic"
    )]
    async fn recover_cancelled_taskless_placeholder(
        self: &Arc<Self>,
        expected_turn_state: &Arc<tokio::sync::Mutex<TurnState>>,
    ) {
        let recovered = {
            let mut active_turn = self.active_turn.lock().await;
            if active_turn.as_ref().is_some_and(|active_turn| {
                active_turn.task.is_none()
                    && active_turn.terminal.is_none()
                    && Arc::ptr_eq(&active_turn.turn_state, expected_turn_state)
            }) {
                let recovered_work = self
                    .input_queue
                    .recover_pending_input_for_turn_state(
                        expected_turn_state.as_ref(),
                        /*suppress_mail_start*/ false,
                    )
                    .await;
                *active_turn = None;
                Some((recovered_work, true))
            } else if active_turn.as_ref().is_some_and(|active_turn| {
                Arc::ptr_eq(&active_turn.turn_state, expected_turn_state)
            }) {
                None
            } else {
                Some((
                    self.input_queue
                        .recover_pending_input_for_turn_state(
                            expected_turn_state.as_ref(),
                            /*suppress_mail_start*/ false,
                        )
                        .await,
                    false,
                ))
            }
        };
        let Some((recovered_work, cleared_placeholder)) = recovered else {
            return;
        };
        if cleared_placeholder && !recovered_work {
            self.notify_taskless_turn_cleared();
        }
    }

    fn notify_taskless_turn_cleared(self: &Arc<Self>) {
        // Startup callers may hold admission and extension transaction permits.
        // Notify asynchronously so idle contributors can reacquire them.
        let session = Arc::clone(self);
        self.terminal_tasks.spawn(async move {
            session.emit_thread_idle_lifecycle_if_idle().await;
        });
    }

    async fn on_task_finished(
        self: &Arc<Self>,
        turn_id: &str,
        result: std::result::Result<SessionTaskResult, tokio::task::JoinError>,
    ) {
        let outcome = match result {
            Ok(Ok(result)) => TurnTerminalOutcome::Completed {
                result: Box::new(result),
            },
            Ok(Err(err)) => TurnTerminalOutcome::ReturnedError(err),
            Err(err) if err.is_cancelled() => {
                TurnTerminalOutcome::WorkerJoinFailed(WorkerJoinFailure::Cancelled)
            }
            Err(_) => TurnTerminalOutcome::WorkerJoinFailed(WorkerJoinFailure::Panicked),
        };
        let _ = self.schedule_turn_terminal(Some(turn_id), outcome).await;
    }

    /// Starts a regular turn when the session is idle and pending work is waiting.
    ///
    /// Pending work currently includes mailbox mail marked with `trigger_turn`.
    ///
    /// This helper generates a fresh sub-id for the synthetic turn before delegating to the
    /// explicit-sub-id variant.
    pub(crate) async fn maybe_start_turn_for_pending_work(self: &Arc<Self>) {
        self.maybe_start_turn_for_pending_work_with_sub_id(uuid::Uuid::new_v4().to_string())
            .await;
    }

    /// Starts a regular turn with the provided sub-id when pending work should wake an idle
    /// session.
    ///
    /// The turn is created only when there is mailbox mail marked with `trigger_turn`, and only
    /// if the session is currently idle.
    pub(crate) async fn maybe_start_turn_for_pending_work_with_sub_id(
        self: &Arc<Self>,
        mut sub_id: String,
    ) {
        while self.try_start_pending_work(sub_id).await {
            // Do not assign another legitimate wake the revoked reservation's
            // identity. Its mailbox FIFO and provenance are selected afresh.
            sub_id = uuid::Uuid::new_v4().to_string();
        }
    }

    async fn try_start_pending_work(self: &Arc<Self>, sub_id: String) -> bool {
        if self
            .shutting_down
            .load(std::sync::atomic::Ordering::Acquire)
            || self.terminal_interaction_pending.load(Ordering::Acquire)
            || self.session_start_suspended.load(Ordering::Acquire)
        {
            tracing::debug!(target: "codex_input_custody", phase = "pending_wake_blocked", thread_id = %self.thread_id, hook_suspended = self.session_start_suspended.load(Ordering::Acquire), "input custody boundary");
            return false;
        }
        if !self.input_queue.has_pending_turn_start_work().await {
            return false;
        }

        // All turn-start paths reserve the active slot while holding the same
        // admission guard. This keeps the pending-work path from publishing a
        // taskless placeholder ahead of an already admitted client start.
        let Ok(task_start_permit) = self.task_start_gate.acquire().await else {
            unreachable!("session-owned task-start semaphore is never closed");
        };
        if self
            .shutting_down
            .load(std::sync::atomic::Ordering::Acquire)
            || self.terminal_interaction_pending.load(Ordering::Acquire)
            || self.session_start_suspended.load(Ordering::Acquire)
            || !self.input_queue.has_pending_turn_start_work().await
        {
            return false;
        }

        let turn_state = {
            let mut active_turn = self.active_turn.lock().await;
            if active_turn.is_some()
                || self.terminal_interaction_pending.load(Ordering::Acquire)
                || self
                    .shutting_down
                    .load(std::sync::atomic::Ordering::Acquire)
            {
                return false;
            }
            let active_turn = active_turn.insert(ActiveTurn::default());
            Arc::clone(&active_turn.turn_state)
        };
        let mut startup_guard = TasklessTurnStartupGuard::new(self, Arc::clone(&turn_state));

        let turn_context = self.new_default_admitted_turn_with_sub_id(sub_id).await;
        self.maybe_emit_model_warnings_for_turn(turn_context.as_ref())
            .await;
        let retry_turn_id = turn_context.sub_id.clone();
        let retry_version = turn_context.multi_agent_version;
        let retry_source = turn_context.session_source.clone();
        // Context construction can outlive an interrupt that clears this wakeup's
        // placeholder; installation stays bound to the original reservation.
        let result = self
            .start_task_locked(
                &task_start_permit,
                Some(&turn_state),
                turn_context,
                Vec::new(),
                RegularTask::new(),
                /*pending_work_start*/ true,
                )
            .await;
        startup_guard.disarm();
        if matches!(result, Err(CodexErr::AgentLimitReached { .. })) {
            self.schedule_pending_work_capacity_retry(retry_turn_id, retry_version, retry_source);
        }
        matches!(result, Err(CodexErr::TurnAborted))
    }

    fn schedule_pending_work_capacity_retry(
        self: &Arc<Self>,
        turn_id: String,
        multi_agent_version: MultiAgentVersion,
        session_source: SessionSource,
    ) {
        if self.pending_work_retry.swap(true, Ordering::AcqRel) {
            return;
        }
        tracing::debug!(target: "codex_input_custody", phase = "capacity_wait", thread_id = %self.thread_id, turn_id = %turn_id, "input custody boundary");
        let pending = Arc::clone(&self.pending_work_retry);
        let session = Arc::downgrade(self);
        let control = self.services.agent_control.clone();
        let cancelled = self.startup_cancellation.clone();
        self.terminal_tasks.spawn(async move {
            struct Reset(Arc<AtomicBool>);
            impl Drop for Reset {
                fn drop(&mut self) { self.0.store(false, Ordering::Release); }
            }
            let reset = Reset(pending);
            let guard = tokio::select! {
                biased;
                _ = cancelled.cancelled() => return,
                guard = control.wait_for_execution_capacity(multi_agent_version, &session_source) => guard,
            };
            let Some(session) = session.upgrade() else { return; };
            tracing::debug!(target: "codex_input_custody", phase = "capacity_wake", thread_id = %session.thread_id, turn_id = %turn_id, "input custody boundary");
            // Registration holds the acquired permit until exactly this retry
            // consumes it, or drops it if the input/turn/shutdown state changed.
            let Ok(_registration) = control.register_execution_permit(
                session.thread_id, &turn_id, guard,
            ) else { return; };
            drop(reset);
            Box::pin(session.maybe_start_turn_for_pending_work_with_sub_id(turn_id)).await;
        });
    }

    pub async fn abort_all_tasks(self: &Arc<Self>, reason: TurnAbortReason) {
        let schedule = self
            .schedule_turn_terminal(None, TurnTerminalOutcome::Aborted(reason))
            .await;
        if let Some(coordinator) = schedule.coordinator() {
            coordinator.wait_completed().await;
        }
    }

    pub(crate) async fn request_task_interrupt(self: &Arc<Self>) {
        let had_active_turn = self.active_turn.lock().await.is_some();
        self.schedule_turn_terminal(
            None,
            TurnTerminalOutcome::Aborted(TurnAbortReason::Interrupted),
        )
        .await;
        if !had_active_turn {
            self.cancel_mcp_startup().await;
        }
    }

    pub(crate) async fn abort_turn_if_active(
        self: &Arc<Self>,
        turn_id: &str,
        reason: TurnAbortReason,
    ) -> CodexResult<bool> {
        let observation = codex_protocol::timing::observations::Span::start_queued(
            "cancel_request", &self.thread_id.to_string(), turn_id, turn_id,
            serde_json::json!({"reason":reason}));
        let schedule = self
            .schedule_turn_terminal(Some(turn_id), TurnTerminalOutcome::Aborted(reason))
            .await;
        // Scheduling accepts cancellation; it does not declare the turn settled.
        // The app-server listener owns the response after terminal persistence
        // and queue pausing. Its wait must not become a spurious core error.
        let matched = schedule.matched();
        observation.finish("scheduled", serde_json::json!({"matched":matched,
            "settlement":"terminal_persistence_and_listener_ack_are_separate"}));
        Ok(matched)
    }

    pub(crate) async fn followup_wake_for_active_turn(
        &self,
        turn_id: &str,
        child: codex_protocol::ThreadId,
        registry: &Arc<AgentRegistry>,
    ) -> Arc<FollowupWake> {
        let active = self.active_turn.lock().await;
        let owner = active.as_ref().and_then(|turn| turn.task.as_ref())
            .filter(|task| task.turn_context.sub_id == turn_id)
            .map(|task| task.turn_context.followup_owner());
        if let Some(owner) = &owner {
            registry.remember_followup_turn(self.thread_id, turn_id, owner);
        }
        FollowupWake::new(owner, registry, self.thread_id, child)
    }

    /// A Stop can still address this turn while another outcome owns its
    /// terminal event. Revoke the exact wakes without replacing that outcome.
    fn stop_followups_of_terminalizing_turn(self: &Arc<Self>, turn_id: &str) {
        let Some(owner) = self.services.agent_control.registry()
            .followup_turn(self.thread_id, turn_id)
        else {
            return;
        };
        if !owner.seal() {
            return;
        }
        let turn_id = turn_id.to_owned();
        let session = Arc::clone(self);
        self.terminal_tasks.spawn(async move {
            let (_, warning, needs_retry) = session.interrupt_agents_owned_by_turn(
                &turn_id,
                &owner,
                /*include_spawn_branch*/ false,
                "Cancellation was requested for the follow-ups of this terminalizing turn.",
            ).await;
            if needs_retry {
                session.remember_owned_stop_target(&turn_id, &owner, /*include_spawn_branch*/ false);
            }
            if let Some(message) = warning {
                session.send_event_raw(codex_protocol::protocol::Event {
                    id: turn_id,
                    msg: EventMsg::Warning(WarningEvent { message }),
                }).await;
            }
        });
    }

    pub(crate) async fn interrupt_followup_turn(
        self: &Arc<Self>,
        turn_id: &str,
        wake: &Arc<FollowupWake>,
    ) -> bool {
        self.schedule_turn_terminal_with_owner(
            Some(turn_id),
            TurnTerminalOutcome::Aborted(TurnAbortReason::Interrupted),
            Some(OwnedInterrupt::Followup(wake)),
        ).await.matched()
    }

    pub(crate) async fn interrupt_spawn_owned_agent(
        self: &Arc<Self>,
        registry: &AgentRegistry,
        root: codex_protocol::ThreadId,
    ) -> bool {
        self.schedule_turn_terminal_with_owner(
            None,
            TurnTerminalOutcome::Aborted(TurnAbortReason::Interrupted),
            Some(OwnedInterrupt::SpawnBranch { registry, root }),
        ).await.matched()
    }

    fn schedule_turn_terminal<'a>(
        self: &'a Arc<Self>,
        expected_turn_id: Option<&'a str>,
        outcome: TurnTerminalOutcome,
    ) -> BoxFuture<'a, TerminalSchedule> {
        self.schedule_turn_terminal_with_owner(expected_turn_id, outcome, None)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "A taskless cancellation must recover input before releasing the reservation"
    )]
    fn schedule_turn_terminal_with_owner<'a>(
        self: &'a Arc<Self>,
        expected_turn_id: Option<&'a str>,
        outcome: TurnTerminalOutcome,
        owner: Option<OwnedInterrupt<'a>>,
    ) -> BoxFuture<'a, TerminalSchedule> {
        Box::pin(async move {
            let (task, turn_state, permit, coordinator) = {
                let mut active = self.active_turn.lock().await;
                let spawn_owned = match owner {
                    Some(OwnedInterrupt::SpawnBranch { registry, root }) => {
                        // Discovery may predate a real follow-up start. Do not
                        // deliver the legacy branch interrupt to its successor.
                        if registry.has_followup_started(root) {
                            return TerminalSchedule::NotFound;
                        }
                        true
                    }
                    _ => false,
                };
                let Some(active_turn) = active.as_mut() else {
                    if spawn_owned {
                        self.cancel_mcp_startup().await;
                        return TerminalSchedule::StartupInterrupted;
                    }
                    return TerminalSchedule::NotFound;
                };
                if let Some(OwnedInterrupt::Followup(wake)) = owner
                    && (!wake.is_direct_child()
                        || !active_turn.task.as_ref().is_some_and(|task| {
                            task.turn_context.owns_incoming_followup(wake)
                        }))
                {
                    return TerminalSchedule::NotFound;
                }
                match active_turn.terminal.as_ref().cloned() {
                    Some(coordinator) => {
                        if expected_turn_id.is_some_and(|turn_id| coordinator.turn_id() != turn_id)
                        {
                            return TerminalSchedule::NotFound;
                        }
                        let worker_finished = active_turn
                            .task
                            .as_ref()
                            .is_some_and(|task| task.worker_done.load(Ordering::Acquire));
                        let permit = if worker_finished {
                            coordinator.try_claim_after_worker_finished()
                        } else {
                            coordinator.try_claim()
                        };
                        let user_interrupt = outcome.abort_reason() == Some(TurnAbortReason::Interrupted)
                            && !self.shutting_down.load(Ordering::Acquire);
                        let Some(permit) = permit else {
                            if user_interrupt {
                                self.stop_followups_of_terminalizing_turn(coordinator.turn_id());
                            }
                            return TerminalSchedule::AlreadyRunning(coordinator);
                        };
                        let Some(task) = active_turn.task.take() else {
                            if user_interrupt {
                                self.stop_followups_of_terminalizing_turn(coordinator.turn_id());
                            }
                            return TerminalSchedule::AlreadyRunning(coordinator);
                        };
                        coordinator.seal_tool_call_acceptance(&task.turn_context.turn_timing_state);
                        if user_interrupt || matches!(&outcome, TurnTerminalOutcome::WorkerJoinFailed(_))
                            || matches!(&outcome, TurnTerminalOutcome::ReturnedError(error)
                                if failed_turn_stops_agents(&error.to_error_event(None), &outcome))
                        {
                            task.turn_context.followup_owner().seal();
                        }
                        self.terminal_interaction_pending
                            .store(true, Ordering::Release);
                        (
                            task,
                            Arc::clone(&active_turn.turn_state),
                            permit,
                            coordinator,
                        )
                    }
                    None => {
                        // A legacy spawn-branch discovery does not identify a
                        // turn reservation. It may have been made by a valid
                        // successor wake after discovery; exact follow-up
                        // revocation already fences its own installation.
                        if !spawn_owned && expected_turn_id.is_none() && active_turn.task.is_none() {
                            // Claim a taskless interruption under the same lock
                            // used for installation, without leaving a gap in
                            // which this reservation could become a running task.
                            let recovered = self.input_queue
                                .recover_pending_input_for_turn_state(
                                    &active_turn.turn_state,
                                    /*suppress_mail_start*/ true,
                                )
                                .await;
                            *active = None;
                            if !recovered {
                                self.notify_taskless_turn_cleared();
                            }
                            return TerminalSchedule::StartupInterrupted;
                        }
                        return TerminalSchedule::NotFound;
                    }
                }
            };

            // Shutdown cancels running turns through the interrupt path, and a
            // worker can observe that cancellation before the shutdown abort
            // claims the terminal. Report either as the shutdown it was.
            let abort_reason = match outcome.abort_reason() {
                Some(TurnAbortReason::Interrupted)
                    if self.shutting_down.load(Ordering::Acquire) =>
                {
                    Some(TurnAbortReason::SessionShutdown)
                }
                reason => reason,
            };
            let finalizer_span = task.task_span.clone();
            let terminal_turn_id = coordinator.turn_id().to_string();
            let finalizer_coordinator = Arc::clone(&coordinator);
            let session = Arc::clone(self);
            let terminal_dispatch_owner = task.turn_context.agent_task_binding.get()
                .and_then(Option::as_ref).map(|binding| {
                    self.services.agent_control.task_coordinator()
                        .own_terminal_dispatch(binding.clone(), terminal_turn_id.clone())
                });
            self.terminal_tasks.spawn(
                async move {
                    let mut finalization = TerminalFinalization {
                        task,
                        turn_state,
                        coordinator: finalizer_coordinator,
                        outcome,
                        abort_reason,
                        permit: Some(permit),
                        worker_failure_reported: false,
                        worker_error_append_unconfirmed: false,
                        selected_terminal_event: None,
                        paired_lifecycle_gap: None,
                        published_terminal_event: None,
                        terminal_dispatch_source: None,
                        terminal_dispatch_owner,
                        terminal_post_dispatch_completed: false,
                        terminal_lifecycle_dispatched: false,
                        restart_for_pending_input: false,
                    };
                    if AssertUnwindSafe(session.finalize_turn_terminal(&mut finalization))
                        .catch_unwind()
                        .await
                        .is_err()
                    {
                        warn!(
                            turn_id = %terminal_turn_id,
                            "turn terminal finalizer panicked; running ordinary fail-safe cleanup"
                        );
                        let _ = AssertUnwindSafe(
                            session.finalize_turn_terminal_fail_safe(&mut finalization),
                        )
                        .catch_unwind()
                        .await;
                    }
                    if !finalization.coordinator.interaction_released() {
                        let _ = session.detach_terminal_turn(&mut finalization).await;
                    }
                    if let Some(permit) = finalization.permit.take() {
                        permit.complete_cleanup();
                    }
                    // Returned store failures, unlike panics, also retain the exact
                    // published event. Retry after releasing interaction/capacity;
                    // never sample a successor turn or publish another terminal event.
                    let turn_context = finalization.task.turn_context.as_ref();
                    if !finalization.terminal_post_dispatch_completed
                        && let Some(event) = finalization.terminal_dispatch_source.as_ref()
                    {
                        for delay_ms in [100_u64, 500, 2_000] {
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                            let dispatched = tokio::time::timeout(
                                Duration::from_secs(5),
                                AssertUnwindSafe(session.finish_terminal_event_dispatch(turn_context, event))
                                    .catch_unwind(),
                            ).await.is_ok_and(|result| result.unwrap_or(false));
                            if dispatched {
                                finalization.terminal_post_dispatch_completed = true;
                                break;
                            }
                        }
                        if !finalization.terminal_post_dispatch_completed {
                            session.park_terminal_event_dispatch(turn_context, event).await;
                            warn!(turn_id = %terminal_turn_id,
                                "terminal dispatch retries exhausted; retained obligations remain recoverable");
                        }
                    }
                    if finalization.terminal_dispatch_owner.is_none()
                        && let Some(binding) = turn_context.agent_task_binding.get().and_then(Option::as_ref)
                    {
                        // Binding can be initialized after the claim, then an
                        // early error can fence status before either finalizer
                        // reaches terminal publication.
                        session.services.agent_control.task_coordinator()
                            .finish_terminal_dispatch(binding.attempt_id, &terminal_turn_id);
                    }
                    drop(finalization.terminal_dispatch_owner.take());
                    session.services.agent_control.task_coordinator()
                        .finish_task_usage(
                            session.thread_id, &terminal_turn_id,
                            /*worker_stopped*/ false, &turn_context.session_telemetry,
                        ).await;
                }
                .instrument(finalizer_span),
            );

            TerminalSchedule::Started(coordinator)
        })
    }

    async fn detach_terminal_turn(&self, finalization: &mut TerminalFinalization) -> bool {
        if finalization.coordinator.interaction_released() {
            return false;
        }
        self.services
            .code_mode_service
            .retire_delivery_turn(&finalization.task.turn_context.sub_id);
        self.hooks()
            .finish_turn(self.session_id().into(), &finalization.task.turn_context.sub_id);
        drop(finalization.task._agent_execution_guard.take());
        let mut active = self.active_turn.lock().await;
        if active.as_ref().is_some_and(|active_turn| {
            active_turn.task.is_none()
                && Arc::ptr_eq(&active_turn.turn_state, &finalization.turn_state)
        }) {
            *active = None;
        }
        let detached = active.as_ref().is_none_or(|active_turn| {
            !Arc::ptr_eq(&active_turn.turn_state, &finalization.turn_state)
        });
        self.terminal_interaction_pending
            .store(false, Ordering::Release);
        if let Some(permit) = finalization.permit.as_ref() {
            permit.mark_interaction_released();
        }
        tracing::info!(target: "codex_task_observation", schema_version = 1,
            thread_id = %self.thread_id, turn_id = %finalization.task.turn_context.sub_id,
            phase = "interaction_released", clock = "unix_wall_ms",
            at_unix_ms = chrono::Utc::now().timestamp_millis(),
            "task boundary observation");
        detached
    }

    async fn emit_post_terminal_metrics(
        &self,
        turn_tool_calls: u64,
        turn_token_usage: &TokenUsage,
    ) {
        self.services.session_telemetry.histogram(
            TURN_TOOL_CALL_METRIC,
            i64::try_from(turn_tool_calls).unwrap_or(i64::MAX),
            &[],
        );
        let current_span = Span::current();
        for (span_field, token_type, value) in [
            (
                "codex.turn.token_usage.input_tokens",
                "input",
                turn_token_usage.known_input(),
            ),
            (
                "codex.turn.token_usage.cached_input_tokens",
                "cached_input",
                turn_token_usage.known_cached_input(),
            ),
            (
                "codex.turn.token_usage.non_cached_input_tokens",
                "non_cached_input",
                turn_token_usage.known_non_cached_input(),
            ),
            (
                "codex.turn.token_usage.output_tokens",
                "output",
                turn_token_usage.known_output(),
            ),
            (
                "codex.turn.token_usage.reasoning_output_tokens",
                "reasoning_output",
                turn_token_usage.known_reasoning_output(),
            ),
            (
                "codex.turn.token_usage.total_tokens",
                "total",
                turn_token_usage.known_total(),
            ),
        ] {
            if let Some(value) = value {
                current_span.record(span_field, value);
                self.services.session_telemetry.histogram(
                    TURN_TOKEN_USAGE_METRIC,
                    value,
                    &[("token_type", token_type)],
                );
            }
        }
    }

    async fn emit_worker_join_failure_before_terminal(
        &self,
        finalization: &mut TerminalFinalization,
        turn_context: &TurnContext,
    ) {
        if finalization.worker_failure_reported {
            return;
        }
        let TurnTerminalOutcome::WorkerJoinFailed(failure) = &finalization.outcome else {
            return;
        };
        let failure_kind = match failure {
            WorkerJoinFailure::Cancelled => "cancelled",
            WorkerJoinFailure::Panicked => "panicked",
        };
        let append_confirmed = self
            .send_terminal_worker_error(
                turn_context,
                ErrorEvent {
                    message: format!(
                        "The turn worker {failure_kind} before terminal bookkeeping completed."
                    ),
                    codex_error_info: Some(CodexErrorInfo::InternalServerError),
                },
            )
            .await;
        finalization.worker_error_append_unconfirmed = !append_confirmed;
        finalization.worker_failure_reported = true;
    }

    async fn dispatch_terminal_lifecycle(&self, finalization: &mut TerminalFinalization) {
        if finalization.terminal_lifecycle_dispatched {
            return;
        }
        // A panic after an observer accepted its callback must not replay that callback.
        finalization.terminal_lifecycle_dispatched = true;
        let turn_context = &finalization.task.turn_context;
        if let Some(reason) = finalization.abort_reason.clone() {
            self.emit_turn_abort_lifecycle(reason, turn_context.extension_data.as_ref())
                .await;
        } else {
            self.emit_turn_stop_lifecycle(turn_context.extension_data.as_ref())
                .await;
        }
    }

    async fn publish_terminal_outcome(
        self: &Arc<Self>,
        finalization: &mut TerminalFinalization,
        mut event: EventMsg,
        restart_for_terminal_outcome: bool,
        flush_and_observe_idle: bool,
    ) -> bool {
        let turn_context = Arc::clone(&finalization.task.turn_context);
        let worker_error_gap = finalization.worker_error_append_unconfirmed.then_some(
            "Worker error notification was offered live, but its ordered append was not confirmed.",
        );
        for gap in finalization.paired_lifecycle_gap.as_deref().into_iter().chain(worker_error_gap) {
            let timing = match &mut event {
                EventMsg::TurnComplete(event) => &mut event.timing,
                EventMsg::TurnAborted(event) => &mut event.timing,
                _ => unreachable!("terminal publication only accepts terminal events"),
            };
            timing
                .get_or_insert_with(Default::default)
                .completion_assessment
                .get_or_insert_with(Default::default)
                .verification_gaps
                .push(gap.to_owned());
        }
        if finalization.terminal_dispatch_owner.is_none()
            && let Some(binding) = turn_context.agent_task_binding.get().and_then(Option::as_ref)
        {
            finalization.terminal_dispatch_owner = Some(self.services.agent_control.task_coordinator()
                .own_terminal_dispatch(binding.clone(), turn_context.sub_id.clone()));
        }
        // Only a retry can have an earlier append from this terminal owner.
        let recovering_publication = finalization.selected_terminal_event.is_some();
        // Preserve the original outcome even if publication panics before live acceptance.
        let event = finalization
            .selected_terminal_event
            .get_or_insert(event)
            .clone();
        let was_published = finalization.published_terminal_event.is_some();
        let published_event = self
            .publish_terminal_event(
                turn_context.as_ref(),
                event,
                &mut finalization.published_terminal_event,
                &mut finalization.terminal_dispatch_source,
                recovering_publication,
            )
            .await;
        if !was_published && finalization.published_terminal_event.is_some() {
            tracing::info!(target: "codex_task_observation", schema_version = 1,
                thread_id = %self.thread_id, turn_id = %turn_context.sub_id,
                phase = "terminal_published", clock = "unix_wall_ms",
                at_unix_ms = chrono::Utc::now().timestamp_millis(),
                "task boundary observation");
        }
        // Settle the live publication attempt and status transition before
        // successor admission. A refused send cannot hold admission forever.
        // Do not acquire task_start_gate here: a replacement holds it while
        // waiting for this coordinator. Optional post-dispatch work stays outside.
        let cleared_active_turn = self.detach_terminal_turn(finalization).await;
        let restart_allowed = cleared_active_turn
            && finalization
                .outcome
                .allows_pending_input_restart(finalization.published_terminal_event.as_ref());
        let restart_requested =
            restart_for_terminal_outcome || finalization.restart_for_pending_input;
        let wake = async {
            // Mail received before detach may already have tried the terminal
            // fence. Never wake for a refused terminal or a failed turn.
            if restart_allowed
                && (restart_requested || self.input_queue.has_trigger_turn_mailbox_items().await)
            {
                self.maybe_start_turn_for_pending_work().await;
            }
        };
        let after_publication = async {
            if !finalization.terminal_post_dispatch_completed {
                // Commit the result before polling cleanup or wake, which
                // can panic. Recovery must not replay a settled dispatch.
                // The durable reconciliation and mailbox delivery are keyed
                // to this event. Timeout leaves the same event with the retry
                // owner, rather than re-publishing it or sampling another turn.
                finalization.terminal_post_dispatch_completed = tokio::time::timeout(
                    Duration::from_secs(5),
                    self.finish_terminal_event_dispatch(&turn_context, &published_event),
                )
                .await
                .unwrap_or(false);
            }
            if flush_and_observe_idle {
                let _ = self.flush_rollout().await;
                if cleared_active_turn {
                    self.emit_thread_idle_lifecycle_if_idle().await;
                }
            }
        };
        let has_parent_dispatch = turn_context.multi_agent_version
            == MultiAgentVersion::V2
            && matches!(
                &turn_context.session_source,
                codex_protocol::protocol::SessionSource::SubAgent(
                    codex_protocol::protocol::SubAgentSource::ThreadSpawn { agent_path: Some(_), .. }
                )
            );
        if restart_allowed && !has_parent_dispatch {
            // Independent ready work can use the released interaction slot
            // without waiting for optional flush or idle bookkeeping.
            let ((), wake_result) = tokio::join!(after_publication, AssertUnwindSafe(wake).catch_unwind());
            if let Err(payload) = wake_result {
                std::panic::resume_unwind(payload);
            }
        } else if restart_allowed {
            // Give child handoff its healthy-path order ahead of local reuse
            // of the child slot, without turning a stalled handoff into a fence.
            tokio::pin!(after_publication);
            tokio::select! {
                biased;
                () = &mut after_publication => wake.await,
                _ = tokio::time::sleep(Duration::from_secs(5)) => {
                    let ((), wake_result) = tokio::join!(
                        after_publication,
                        AssertUnwindSafe(wake).catch_unwind(),
                    );
                    if let Err(payload) = wake_result {
                        std::panic::resume_unwind(payload);
                    }
                }
            }
        } else {
            after_publication.await;
        }
        cleared_active_turn
    }

    async fn finalize_turn_terminal(self: &Arc<Self>, finalization: &mut TerminalFinalization) {
        let turn_context = Arc::clone(&finalization.task.turn_context);
        turn_context
            .turn_metadata_state
            .cancel_git_enrichment_task();

        let requires_abort_cleanup = matches!(
            finalization.outcome,
            TurnTerminalOutcome::Aborted(_) | TurnTerminalOutcome::WorkerJoinFailed(_)
        );
        if requires_abort_cleanup {
            trace!(
                task_kind = ?finalization.task.kind,
                sub_id = %turn_context.sub_id,
                "quiescing task before terminal finalization"
            );
            // Record the reason before signalling, so a tool woken by this
            // cancellation reports the turn's own abort rather than defaulting
            // to a user interrupt.
            if let Some(reason) = finalization.abort_reason.clone() {
                let _ = turn_context
                    .cancellation_cause
                    .set(CancellationCause::TurnAborted { reason });
            }
            finalization.task.cancellation_token.cancel();
        }

        let interrupted = finalization.abort_reason == Some(TurnAbortReason::Interrupted);
        let known_fatal_error = match &finalization.outcome {
            TurnTerminalOutcome::WorkerJoinFailed(_) => true,
            TurnTerminalOutcome::ReturnedError(error) if finalization.abort_reason.is_none() => {
                failed_turn_stops_agents(&error.to_error_event(None), &finalization.outcome)
            }
            TurnTerminalOutcome::Completed { .. } if finalization.abort_reason.is_none() => {
                turn_context.terminal_error.lock().await.as_ref().is_some_and(|error| {
                    failed_turn_stops_agents(error, &finalization.outcome)
                })
            }
            _ => false,
        };
        // Enqueue owned descendant stops alongside worker quiescence, before
        // history, command cleanup, and extension callbacks can stall it.
        tokio::join!(
            quiesce_turn_tasks(&mut finalization.task, requires_abort_cleanup),
            async {
                if interrupted {
                    // Reparented/detached and earlier-turn children are
                    // outside this turn's ownership fence.
                    self.interrupt_turn_owned_agents(&turn_context, false).await;
                } else if known_fatal_error {
                    self.interrupt_spawned_agents_after_failed_turn(&turn_context).await;
                }
            },
        );
        if finalization.abort_reason.is_some() {
            self.settle_paired_lifecycle(finalization).await;
        }
        self.services
            .command_execution
            .finish_turn_before_terminal(&turn_context.sub_id)
            .await;

        // Settle request counts before abort/lifecycle observers can close the
        // actor's metric scope. No persistence or extension callback is awaited.
        let usage_changed = self.settle_terminal_task_usage(&turn_context).await;
        let task_abort_reason = finalization
            .abort_reason
            .as_ref()
            .filter(|_| requires_abort_cleanup);
        if let Some(finalize) =
            finalization.task.task.finalize(self, &turn_context, task_abort_reason)
        {
            finalize.await;
        }
        if usage_changed {
            self.send_token_count_event(turn_context.as_ref()).await;
        }

        // Accepted tool completions can still own context extraction and identity
        // preparation after the sampling worker stops. Let their ordered commits
        // finish before synthesizing outputs for calls that truly have none.
        // Execution and its durable record are separate outcomes, so a record
        // that could not be saved is reported to the client, not only logged.
        let mut unsaved_records = Vec::new();
        if matches!(finalization.outcome, TurnTerminalOutcome::Aborted(_))
            && let Err(err) = self.cancel_turn_receipts(&turn_context.sub_id).await
        {
            warn!(turn_id = %turn_context.sub_id, "failed to revoke cancelled input receipts: {err}");
            unsaved_records.push(format!("cancelled input receipts ({err})"));
        }
        if let Err(err) = self
            .flush_rollout_after_ordered_commits(&turn_context)
            .await
        {
            warn!(
                turn_id = %turn_context.sub_id,
                "failed to flush rollout before terminal event: {err}"
            );
            unsaved_records.push(format!("conversation history ({err})"));
        }
        if let Err(err) = self
            .persist_missing_call_outputs_durable(&turn_context)
            .await
        {
            warn!(
                turn_id = %turn_context.sub_id,
                "failed to persist missing tool outputs before terminal event: {err}"
            );
            unsaved_records.push(format!("synthesized tool outputs ({err})"));
        }
        if let Err(err) = self.flush_tool_history_persistence().await {
            warn!(turn_id = %turn_context.sub_id, "failed to checkpoint tool history before terminal event: {err}");
            unsaved_records.push(format!("tool history ({err})"));
        }
        turn_context.turn_timing_state.begin_finalization();

        let abort_reason = finalization.abort_reason.clone();
        self.emit_worker_join_failure_before_terminal(finalization, turn_context.as_ref())
            .await;

        let history_marker = if matches!(
            abort_reason,
            Some(TurnAbortReason::Interrupted | TurnAbortReason::SessionShutdown)
        ) {
            let mode = InterruptedTurnHistoryMarker::from_config_and_version(
                turn_context.config.as_ref(),
                turn_context.multi_agent_version,
            );
            if matches!(mode, InterruptedTurnHistoryMarker::Disabled) {
                None
            } else if abort_reason == Some(TurnAbortReason::SessionShutdown) {
                let history = self.clone_history().await;
                let plan = self.services.plan_store.snapshot().await;
                let guidance = crate::context::TurnAborted::shutdown_guidance(
                    history.raw_items(),
                    plan.as_ref(),
                );
                turn_boundary_history_marker(mode, &guidance, &guidance)
            } else {
                let history = self.clone_history().await;
                let plan = self.services.plan_store.snapshot().await;
                let guidance = crate::context::TurnAborted::interrupted_guidance(
                    history.raw_items(),
                    plan.as_ref(),
                    matches!(mode, InterruptedTurnHistoryMarker::Developer),
                );
                turn_boundary_history_marker(mode, &guidance, &guidance)
            }
        } else {
            None
        };
        if let Some(marker) = history_marker
            && let Err(err) = self
                .record_conversation_items_durable(&turn_context, std::slice::from_ref(&marker))
                .await
        {
            warn!(
                turn_id = %turn_context.sub_id,
                "failed to persist interrupted-turn marker before terminal event: {err}"
            );
            unsaved_records.push(format!("interrupted-turn marker ({err})"));
        }
        if !unsaved_records.is_empty() {
            self.send_terminal_record_warning(
                &turn_context.sub_id,
                unsaved_turn_record_warning(&turn_context.sub_id, &unsaved_records.join("; ")),
            )
            .await;
        }

        // Quiescing a broken worker is not permission to discard acknowledged
        // input. Recovery retains it; allows_pending_input_restart still forbids
        // automatic resampling after worker failure.
        finalization.restart_for_pending_input =
            if matches!(finalization.outcome, TurnTerminalOutcome::Aborted(_)) {
                self.input_queue
                    .clear_pending_for_turn_state(finalization.turn_state.as_ref())
                    .await;
                false
            } else {
                self.input_queue
                    .recover_pending_input_for_turn_state(finalization.turn_state.as_ref(), /*suppress_mail_start*/ false)
                    .await
            };

        // Interrupt hooks have always observed shutdown aborts; keep that.
        if matches!(
            abort_reason,
            Some(TurnAbortReason::Interrupted | TurnAbortReason::SessionShutdown)
        ) {
            run_turn_interrupt_hooks(self, &turn_context).await;
        }
        self.dispatch_terminal_lifecycle(finalization).await;

        let turn_tool_calls = finalization.turn_state.lock().await.tool_calls;

        let repaired_tool_timings = turn_context
            .turn_timing_state
            .repair_terminal_tool_timing_after_durable_projection();
        if repaired_tool_timings > 0 {
            warn!(
                turn_id = %turn_context.sub_id,
                repaired_tool_timings,
                "repaired terminal tool timing pairs from durable output projections"
            );
        }
        if tokio::time::timeout(
            Duration::from_secs(1),
            turn_context
                .turn_timing_state
                .wait_for_tool_closure_after_seal(),
        )
        .await
        .is_err()
        {
            warn!(
                turn_id = %turn_context.sub_id,
                "tool closure did not complete before terminal publication"
            );
        }

        let (last_agent_message, surfaced_result, required_tool_terminal, defer_pending_input) =
            match &finalization.outcome {
                TurnTerminalOutcome::Completed { result } => (
                    result.last_agent_message.clone(),
                    result.surfaced_result.clone(),
                    result.required_tool_terminal.clone(),
                    result.defer_pending_input,
                ),
                _ => (None, None, None, false),
            };
        let error = match &finalization.outcome {
            TurnTerminalOutcome::ReturnedError(CodexErr::TurnAborted) => None,
            TurnTerminalOutcome::ReturnedError(err) => Some(err.to_error_event(None)),
            TurnTerminalOutcome::WorkerJoinFailed(_) => Some(ErrorEvent {
                message: "The turn worker failed before completing normally.".to_string(),
                codex_error_info: Some(CodexErrorInfo::InternalServerError),
            }),
            _ => turn_context.terminal_error.lock().await.clone(),
        };
        // Required-operation stops are recoverable boundaries for the root, but
        // not successful worker handoffs. Preserve the typed tool diagnostic and
        // prevent legacy auto-receipts from converting this stop into Completed.
        let error = error.or_else(|| {
            required_tool_terminal.as_ref()
                .filter(|_| matches!(turn_context.session_source, codex_protocol::protocol::SessionSource::SubAgent(_)))
                .map(|terminal| ErrorEvent {
                    message: terminal.message.clone(),
                    codex_error_info: Some(CodexErrorInfo::Other),
                })
        });
        if let Some(error) = error.as_ref()
            && !known_fatal_error
            && (abort_reason.is_none()
                || matches!(
                    finalization.outcome,
                    TurnTerminalOutcome::WorkerJoinFailed(_)
                ))
        {
            // Preserve the fallback for terminal errors recorded during cleanup.
            if failed_turn_stops_agents(error, &finalization.outcome) {
                self.interrupt_spawned_agents_after_failed_turn(&turn_context)
                    .await;
            } else {
                self.leave_spawned_agents_running_after_failed_turn(&turn_context)
                    .await;
            }
        }
        let last_agent_message = if last_agent_message.is_none()
            && surfaced_result.is_none()
            && turn_context.final_output_json_schema.is_none()
        {
            required_tool_terminal
                .as_ref()
                .map(|terminal| terminal.message.clone())
        } else {
            last_agent_message
        };
        // A turn that ends on an error has no final answer. Report the last
        // message it showed instead of nothing, so clients and a parent agent
        // keep the visible result, and say how the turn ended.
        let last_agent_message = match &error {
            Some(error)
                if last_agent_message.is_none()
                    && surfaced_result.is_none()
                    && abort_reason.is_none()
                    // A stopping-gate failure deliberately withheld the draft. Do not
                    // reconstruct it as a previously displayed assistant message.
                    && !matches!(&finalization.outcome, TurnTerminalOutcome::Completed { result }
                        if result.completion_assessment.as_ref()
                            .and_then(|assessment| assessment.task_disposition.as_ref())
                            .is_some_and(|disposition| disposition.terminal_action == "stopped_with_unresolved_obligations"))
                    && turn_context.final_output_json_schema.is_none() =>
            {
                let history = self.clone_history().await;
                last_message_before_turn_error(
                    history.raw_items(),
                    &turn_context.sub_id,
                    turn_context.collaboration_mode.mode
                        == codex_protocol::config_types::ModeKind::Plan,
                    &error.message,
                )
            }
            _ => last_agent_message,
        };
        // Freeze only after execution-affecting cleanup and result preparation.
        let timing_snapshot = turn_context
            .turn_timing_state
            .complete_snapshot(&self.thread_id.to_string(), &turn_context.sub_id);
        tracing::info!(target: "codex_task_observation", schema_version = 1,
            thread_id = %self.thread_id, turn_id = %turn_context.sub_id,
            phase = "core_terminal_ready", clock = "unix_wall_ms",
            at_unix_ms = chrono::Utc::now().timestamp_millis(),
            "task boundary observation");
        if let Some(duration) = timing_snapshot.inclusive_duration() {
            turn_context.session_telemetry.record_duration(
                TURN_E2E_DURATION_METRIC,
                duration,
                &[("boundary", "core_terminal_snapshot")],
            );
        }
        let mut archived_timing = timing_snapshot.protocol_timing();
        turn_context.turn_timing_state.retain_overflow_details(&mut archived_timing, turn_context.config.ephemeral).await;
        let mut timing = archived_timing;
        if let TurnTerminalOutcome::Completed { result } = &finalization.outcome {
            timing.stop_cause = result.stop_cause;
            timing.completion_assessment = result.completion_assessment.clone();
            timing.final_answer = Some(codex_protocol::protocol::TurnFinalAnswer {
                tail: if error.is_none() && abort_reason.is_none() {
                    turn_context.turn_timing_state.final_tail(
                        result.accepted_final_message.as_ref(),
                        result.surfaced_result.as_ref(),
                    )
                } else {
                    None
                },
                message: if error.is_none() && abort_reason.is_none() {
                    result.accepted_final_message.clone()
                } else {
                    None
                },
            });
            let message = timing.final_answer.as_ref().and_then(|answer| answer.message.as_ref());
            timing.measurement_evidence.get_or_insert_with(|| serde_json::json!({"schemaVersion":1}))["finalRequest"] =
                turn_context.turn_timing_state.accepted_final_request(message);
        }
        crate::turn_timing::attach_wall_clock_profile(&mut timing);
        let mut timing = crate::turn_timing::retain_turn_timing_details(
            timing,
            &turn_context.config.codex_home,
            &self.thread_id.to_string(),
        )
        .await;
        if let Some(disposition) = turn_context.extension_data.get::<codex_protocol::protocol::TurnTaskDisposition>() {
            timing.completion_assessment.get_or_insert_with(Default::default)
                .task_disposition = Some((*disposition).clone());
        }
        if !unsaved_records.is_empty() {
            timing
                .completion_assessment
                .get_or_insert_with(Default::default)
                .verification_gaps
                .push(unsaved_turn_record_warning(
                    &turn_context.sub_id,
                    &unsaved_records.join("; "),
                ));
        }
        if let Some(refusals) = turn_context
            .extension_data
            .get::<crate::agent::task_capabilities::CapabilityRefusals>()
        {
            refusals.apply_to(timing.completion_assessment.get_or_insert_with(Default::default));
        }
        if finalization
            .permit
            .as_ref()
            .is_some_and(TurnTerminalPermit::try_claim_analytics_emission)
        {
            self.services
                .analytics_events_client
                .track_turn_profile(TurnProfileFact {
                    turn_id: turn_context.sub_id.clone(),
                    profile: timing_snapshot.legacy_profile.clone(),
                    timing: Some(timing.clone()),
                });
        }
        let event = if let Some(reason) = abort_reason.clone() {
            EventMsg::TurnAborted(TurnAbortedEvent {
                turn_id: Some(turn_context.sub_id.clone()),
                reason,
                completed_at: timing_snapshot.completed_at_unix_secs,
                duration_ms: timing_snapshot.duration_ms,
                timing: Some(Box::new(timing)),
            })
        } else {
            EventMsg::TurnComplete(TurnCompleteEvent {
                turn_id: turn_context.sub_id.clone(),
                last_agent_message,
                surfaced_result,
                error,
                completed_at: timing_snapshot.completed_at_unix_secs,
                duration_ms: timing_snapshot.duration_ms,
                time_to_first_token_ms: timing_snapshot.time_to_first_token_ms,
                timing: Some(Box::new(timing)),
            })
        };

        // Freeze accounting while this turn still owns the active slot. Deferred
        // reporting must never attribute a newer turn's tokens to this one.
        let turn_token_usage = turn_context.current_turn_usage();
        // The analytics turn event is emitted when `turn/completed` is observed and
        // rejects later facts, so usage must be queued before terminal publication.
        self.services
            .analytics_events_client
            .track_turn_token_usage(TurnTokenUsageFact {
                turn_id: turn_context.sub_id.clone(),
                thread_id: self.thread_id.to_string(),
                token_usage: turn_token_usage.clone(),
            });
        let restart_for_terminal_outcome = abort_reason == Some(TurnAbortReason::Interrupted)
            || required_tool_terminal.is_some()
            || defer_pending_input;
        let cleared_active_turn = self
            .publish_terminal_outcome(
                finalization,
                event,
                restart_for_terminal_outcome,
                /*flush_and_observe_idle*/ false,
            )
            .await;
        self.services
            .command_execution
            .persist_cache_after_terminal()
            .await;
        self.emit_post_terminal_metrics(turn_tool_calls, &turn_token_usage)
            .await;

        if cleared_active_turn {
            self.emit_thread_idle_lifecycle_if_idle().await;
        }
    }

    /// A failed turn is not restarted, and completions from the agents it
    /// started do not wake it, so agents still running would spend tokens on
    /// results no turn reads. Interrupt them (they keep their work and can be
    /// resumed) and tell the user which results wait for the next message.
    /// Only the failures named by `failed_turn_stops_agents` take this path.
    pub(crate) async fn interrupt_spawned_agents_after_failed_turn(
        &self,
        turn_context: &TurnContext,
    ) -> Vec<String> {
        self.interrupt_turn_owned_agents(turn_context, true).await
    }

    /// An ordinary failure of this turn says nothing about the agents it
    /// started, so they finish the work they already have. The failed turn is
    /// not restarted, their completions do not wake it and they cannot
    /// delegate, so no new agent work or inference starts here. Each result is
    /// sealed under its task assignment and queued for this thread's next
    /// message; the queue is in memory, so after a restart the sealed receipt
    /// is the copy a turn reads. The turn is remembered so a stop request can
    /// still reach them.
    async fn leave_spawned_agents_running_after_failed_turn(&self, turn_context: &TurnContext) {
        let control = &self.services.agent_control;
        let label = |thread_id: codex_protocol::ThreadId| {
            control
                .get_agent_metadata(thread_id)
                .and_then(|metadata| metadata.agent_path)
                .map_or_else(|| thread_id.to_string(), |path| path.as_str().to_string())
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let mut running = Vec::new();
        let mut unlisted = false;
        match tokio::time::timeout_at(
            deadline,
            control.list_turn_owned_agent_subtree(self.thread_id, &turn_context.sub_id),
        )
        .await
        {
            Ok(Ok(subtree)) => {
                let children = subtree.into_keys().collect();
                for (thread_id, outcome) in
                    collect_failed_turn_interrupts(children, deadline, |id| async move {
                        if matches!(
                            control.get_status(id).await,
                            crate::agent::AgentStatus::PendingInit
                                | crate::agent::AgentStatus::Running
                        ) {
                            "running"
                        } else {
                            "not_running"
                        }
                    })
                    .await
                {
                    match outcome {
                        "running" => running.push(label(thread_id)),
                        "not_running" => {}
                        _ => unlisted = true,
                    }
                }
            }
            _ => unlisted = true,
        }
        let mut queued = Vec::new();
        for author in self.input_queue.pending_mailbox_authors().await {
            let author = author.as_str().to_string();
            if !queued.contains(&author) {
                queued.push(author);
            }
        }
        let followup_work = turn_context.followup_owner().has_work();
        if !running.is_empty() || unlisted || followup_work {
            self.remember_failed_turn_stop_target(turn_context);
        }
        if running.is_empty() && queued.is_empty() && !unlisted && !followup_work {
            return;
        }
        let mut message =
            "This turn ended on an error, so it will not read results from agents.".to_string();
        if !running.is_empty() {
            message.push_str(&format!(
                " Agents it started or reused keep running until their current work is done: {}. The failure does not request new agent work. Each result is stored with its task assignment and delivered with your next message; after a restart it is not delivered again, so read it with get_agent_task or list_agents. A stop request for this thread stops them.",
                crate::session::turn_execution::bounded_path_list(&running)
            ));
        }
        if unlisted {
            message.push_str(
                " Not every agent could be listed in time; any still running were left running, and a stop request for this thread stops them.",
            );
        }
        if followup_work {
            message.push_str(
                " Previously requested follow-ups may still run. A stop request for this turn revokes their pending wakes and targets only their associated running turns.",
            );
        }
        if !queued.is_empty() {
            message.push_str(&format!(
                " Results queued from {} will be delivered with your next message.",
                crate::session::turn_execution::bounded_path_list(&queued)
            ));
        }
        self.send_terminal_record_warning(&turn_context.sub_id, message)
            .await;
    }

    fn remember_failed_turn_stop_target(&self, turn: &TurnContext) {
        self.remember_owned_stop_target(&turn.sub_id, &turn.followup_owner(), /*include_spawn_branch*/ true);
    }

    fn remember_owned_stop_target(
        &self,
        turn_id: &str,
        followup_owner: &Arc<FollowupTurn>,
        include_spawn_branch: bool,
    ) {
        self.agents_left_running_by_failed_turn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(turn_id.to_owned())
            .and_modify(|target| target.include_spawn_branch |= include_spawn_branch)
            .or_insert_with(|| FailedTurnStop {
                in_flight: false,
                followup_owner: Arc::clone(followup_owner),
                include_spawn_branch,
            });
    }

    /// Stop request for agents a failed or interrupted turn may have left running. With a turn
    /// id it applies only to that turn. Returns whether such a turn was
    /// remembered; the agents may already have finished.
    pub(crate) async fn interrupt_agents_left_running_by_failed_turn(
        &self,
        expected_turn_id: Option<&str>,
    ) -> bool {
        let remembered = &self.agents_left_running_by_failed_turn;
        let (turn_id, followup_owner, include_spawn_branch) = {
            let mut targets = remembered
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let target = match expected_turn_id {
                Some(expected) => targets.get_full_mut(expected).map(|(_, id, target)| (id, target)),
                None => targets.last_mut(),
            };
            let Some((turn_id, target)) = target else {
                return false;
            };
            if target.in_flight {
                return true;
            }
            target.in_flight = true;
            let owner = Arc::clone(&target.followup_owner);
            owner.seal();
            (turn_id.clone(), owner, target.include_spawn_branch)
        };
        let mut claim = FailedTurnStopClaim {
            remembered,
            turn_id: &turn_id,
            needs_retry: true,
            include_spawn_branch,
        };
        let (_, message, needs_retry) = self
            .interrupt_agents_owned_by_turn(
                &turn_id,
                &followup_owner,
                include_spawn_branch,
                "A stop was requested for agents owned by this turn.",
            )
            .await;
        claim.needs_retry = needs_retry;
        drop(claim);
        if let Some(message) = message {
            self.send_terminal_record_warning(&turn_id, message).await;
        }
        true
    }

    async fn interrupt_turn_owned_agents(
        &self,
        turn_context: &TurnContext,
        failed: bool,
    ) -> Vec<String> {
        let (interrupted, message, needs_retry) = self
            .interrupt_agents_owned_by_turn(
                &turn_context.sub_id,
                &turn_context.followup_owner(),
                /*include_spawn_branch*/ true,
                if failed {
                    "This turn ended on an error, so it will not read results from agents."
                } else {
                    "Cancellation was requested for this turn and its owned agents."
                },
            )
            .await;
        if needs_retry {
            self.remember_failed_turn_stop_target(turn_context);
        }
        if let Some(message) = message {
            self.send_terminal_record_warning(&turn_context.sub_id, message)
                .await;
        }
        interrupted
    }

    async fn interrupt_agents_owned_by_turn(
        &self,
        turn_id: &str,
        followup_owner: &FollowupTurn,
        include_spawn_branch: bool,
        lead: &str,
    ) -> (Vec<String>, Option<String>, bool) {
        followup_owner.seal();
        let control = &self.services.agent_control;
        let label = |thread_id: codex_protocol::ThreadId| {
            control
                .get_agent_metadata(thread_id)
                .and_then(|metadata| metadata.agent_path)
                .map_or_else(|| thread_id.to_string(), |path| path.as_str().to_string())
        };
        // One owned budget covers discovery, status reads and independent
        // queues. Dropping this future cancels all outstanding attempts; no
        // detached task can enqueue a late or duplicate interrupt.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let mut interrupted = Vec::new();
        let mut unconfirmed = Vec::new();
        let mut exact = std::collections::HashMap::<_, Vec<_>>::new();
        for (child, child_turn, wake) in followup_owner.started_wakes() {
            exact.entry(child).or_default().push((child_turn, wake));
        }
        let discovery = tokio::time::timeout_at(
            deadline,
            control.list_turn_owned_agent_subtree(self.thread_id, turn_id),
        );
        // Exact follow-ups don't depend on graph I/O. A slow or failed legacy
        // discovery must not consume their delivery budget.
        let exact_delivery = collect_failed_turn_interrupts(
            exact.keys().copied().collect(),
            deadline,
            |id| {
                let targets = &exact[&id];
                async move {
                    let mut failed = false;
                    for (child_turn, wake) in targets {
                        match control.interrupt_followup_turn(id, child_turn, wake).await {
                            Ok(true) => return "enqueued",
                            Ok(false) => {}
                            Err(_) => failed = true,
                        }
                    }
                    if failed { "failed" } else { "not_running" }
                }
            },
        );
        let spawn_delivery = async {
            if !include_spawn_branch {
                return Ok(Vec::new());
            }
            let subtree = match discovery.await {
                Ok(Ok(subtree)) => subtree,
                Ok(Err(_)) => return Err("descendant discovery failed"),
                Err(_) => return Err("descendant discovery timed out; children were not enumerated"),
            };
            let children = subtree.keys().copied().collect();
            Ok(collect_failed_turn_interrupts(children, deadline, |id| {
                let root = subtree[&id];
                async move {
                    if !matches!(
                        control.get_status(id).await,
                        crate::agent::AgentStatus::PendingInit | crate::agent::AgentStatus::Running
                    ) {
                        return "not_running";
                    }
                    match control.interrupt_spawn_owned_agent(id, root).await {
                        Ok(true) => "enqueued",
                        Ok(false) => "not_running",
                        Err(_) => "failed",
                    }
                }
            }).await)
        };
        let (exact_outcomes, spawn_outcomes) = tokio::join!(exact_delivery, spawn_delivery);
        let spawn_outcomes = spawn_outcomes.unwrap_or_else(|failure| {
            unconfirmed.push(failure.to_string());
            Vec::new()
        });
        for (thread_id, outcome) in exact_outcomes.into_iter().chain(spawn_outcomes) {
            match outcome {
                "enqueued" => interrupted.push(label(thread_id)),
                "not_running" => {}
                _ => unconfirmed.push(format!("{} ({outcome})", label(thread_id))),
            }
        }
        let mut queued = Vec::new();
        for author in self.input_queue.pending_mailbox_authors().await {
            let author = author.as_str().to_string();
            if !queued.contains(&author) {
                queued.push(author);
            }
        }
        let needs_retry = !unconfirmed.is_empty();
        if interrupted.is_empty() && queued.is_empty() && !needs_retry {
            return (interrupted, None, false);
        }
        let mut message = lead.to_string();
        if !interrupted.is_empty() {
            message.push_str(&format!(
                " Enqueued interrupt requests for agents it started or reused: {}. This does not confirm they have stopped. They keep their work and can be resumed.",
                crate::session::turn_execution::bounded_path_list(&interrupted)
            ));
        }
        if !unconfirmed.is_empty() {
            message.push_str(&format!(
                " Interrupt delivery was not confirmed for {}. They may still be running.",
                crate::session::turn_execution::bounded_path_list(&unconfirmed)
            ));
        }
        if !queued.is_empty() {
            message.push_str(&format!(
                " Results queued from {} will be delivered with your next message.",
                crate::session::turn_execution::bounded_path_list(&queued)
            ));
        }
        (interrupted, Some(message), needs_retry)
    }

    async fn settle_terminal_task_usage(&self, turn_context: &TurnContext) -> bool {
        let recovered = self.settle_observed_model_usage(turn_context).await;
        let unaccounted = turn_context.turn_timing_state.unaccounted_model_request_count();
        if unaccounted != 0 {
            let replace_last = !turn_context.turn_timing_state.latest_dispatched_model_usage_observed();
            self.record_missing_model_usage(turn_context, unaccounted, replace_last).await;
        }
        unaccounted != 0 || recovered != 0
    }

    async fn settle_paired_lifecycle(&self, finalization: &mut TerminalFinalization) {
        let turn_context = &finalization.task.turn_context;
        let gap = turn_context
            .paired_lifecycle()
            .settle(
                self,
                &turn_context.sub_id,
                FORCED_INTERRUPTION_TIMEOUT,
                finalization.selected_terminal_event.is_some(),
            )
            .await;
        if let Some(gap) = gap
            && finalization.paired_lifecycle_gap.as_ref() != Some(&gap)
        {
            warn!(turn_id = %turn_context.sub_id, "{gap}");
            finalization.paired_lifecycle_gap = Some(gap);
        }
    }

    async fn finalize_turn_terminal_fail_safe(
        self: &Arc<Self>,
        finalization: &mut TerminalFinalization,
    ) {
        let turn_context = Arc::clone(&finalization.task.turn_context);
        turn_context.paired_lifecycle().seal();
        finalization.task.cancellation_token.cancel();
        abort_worker_and_wait(&finalization.task).await;
        self.settle_paired_lifecycle(finalization).await;
        self.settle_terminal_task_usage(&turn_context).await;
        self.services
            .command_execution
            .finish_turn_before_terminal(&turn_context.sub_id)
            .await;
        turn_context
            .turn_metadata_state
            .cancel_git_enrichment_task();
        if !matches!(finalization.outcome, TurnTerminalOutcome::Aborted(_)) {
            finalization.restart_for_pending_input |= self
                .input_queue
                .recover_pending_input_for_turn_state(finalization.turn_state.as_ref(), /*suppress_mail_start*/ false)
                .await;
        }
        if AssertUnwindSafe(self.dispatch_terminal_lifecycle(finalization))
            .catch_unwind()
            .await
            .is_err()
        {
            warn!(turn_id = %turn_context.sub_id, "turn lifecycle observer panicked during fail-safe cleanup");
        }
        turn_context.turn_timing_state.resume_finalization();
        let timing_snapshot = turn_context
            .turn_timing_state
            .complete_snapshot(&self.thread_id.to_string(), &turn_context.sub_id);
        let mut archived_timing = timing_snapshot.protocol_timing();
        turn_context.turn_timing_state.retain_overflow_details(&mut archived_timing, turn_context.config.ephemeral).await;
        let mut timing = archived_timing;
        crate::turn_timing::attach_wall_clock_profile(&mut timing);
        let timing = crate::turn_timing::retain_turn_timing_details(
            timing,
            &turn_context.config.codex_home,
            &self.thread_id.to_string(),
        )
        .await;
        let event = if let Some(reason) = finalization.abort_reason.clone() {
            EventMsg::TurnAborted(TurnAbortedEvent {
                turn_id: Some(turn_context.sub_id.clone()),
                reason,
                completed_at: timing_snapshot.completed_at_unix_secs,
                duration_ms: timing_snapshot.duration_ms,
                timing: Some(Box::new(timing)),
            })
        } else {
            let message =
                "The turn finalizer failed before ordinary terminal cleanup completed.".to_string();
            EventMsg::TurnComplete(TurnCompleteEvent {
                turn_id: turn_context.sub_id.clone(),
                last_agent_message: Some(message.clone()),
                surfaced_result: None,
                error: Some(ErrorEvent {
                    message,
                    codex_error_info: Some(CodexErrorInfo::InternalServerError),
                }),
                completed_at: timing_snapshot.completed_at_unix_secs,
                duration_ms: timing_snapshot.duration_ms,
                time_to_first_token_ms: timing_snapshot.time_to_first_token_ms,
                timing: Some(Box::new(timing)),
            })
        };
        self.input_queue
            .clear_pending_for_turn_state(finalization.turn_state.as_ref())
            .await;
        let restart_for_terminal_outcome = match &finalization.outcome {
            TurnTerminalOutcome::Aborted(TurnAbortReason::Interrupted) => true,
            TurnTerminalOutcome::Completed { result } => {
                result.required_tool_terminal.is_some() || result.defer_pending_input
            }
            _ => false,
        };
        self.publish_terminal_outcome(
            finalization,
            event,
            restart_for_terminal_outcome,
            /*flush_and_observe_idle*/ true,
        )
        .await;
        // Preserve the tracked disk write without gating terminal publication.
        self.services.command_execution.persist_cache_after_terminal().await;
    }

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

