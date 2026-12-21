//! Turn-scoped state and active turn metadata scaffolding.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::OwnedMutexGuard;
use tokio::task::AbortHandle;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::Span;

use codex_protocol::approvals::ElicitationReplyFailure;
use codex_protocol::dynamic_tools::DynamicToolOutcome;
use codex_protocol::protocol::SamplingGenerationId;
use codex_protocol::request_permissions::RequestPermissionProfile;
use codex_protocol::request_permissions::RequestPermissionsResponse;
use codex_protocol::request_permissions::UriAdditionalPermissionProfile;
use codex_protocol::request_user_input::RequestUserInputArgs;
use codex_protocol::request_user_input::RequestUserInputDisposition;
use codex_protocol::request_user_input::RequestUserInputQuestion;
use codex_protocol::request_user_input::RequestUserInputQuestionOption;
use codex_protocol::request_user_input::RequestUserInputResponse;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_rmcp_client::ElicitationResponse;
use codex_sandboxing::policy_transforms::merge_uri_permission_profiles;
use rmcp::model::RequestId;
use tokio::sync::oneshot;

use crate::agent::control::AgentExecutionGuard;
use crate::session::InFlightTurnInput;
use crate::session::PendingApproval;
use crate::session::TurnInputQueue;
use crate::session::turn_context::TurnContext;
use crate::tasks::SessionTask;

pub(crate) type ElicitationReply = Result<ElicitationResponse, ElicitationReplyFailure>;

/// Metadata about the currently running turn.
pub(crate) struct ActiveTurn {
    pub(crate) task: Option<RunningTask>,
    pub(crate) turn_state: Arc<Mutex<TurnState>>,
    pub(crate) terminal: Option<Arc<TurnTerminalCoordinator>>,
}

/// Whether mailbox deliveries should still be folded into the current turn.
///
/// State machine:
/// - A turn starts in `CurrentTurn`, so queued child mail can join the next
///   model request for that turn.
/// - After user-visible terminal output is recorded, we switch to `NextTurn`
///   to leave late child mail queued instead of extending an already shown
///   answer.
/// - If the same task later gets explicit same-turn work again (a steered user
///   prompt or a tool call after an untagged preamble), we reopen `CurrentTurn`
///   so that pending child mail is drained into that follow-up request.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum MailboxDeliveryPhase {
    /// Incoming mailbox messages can still be consumed by the current turn.
    #[default]
    CurrentTurn,
    /// The current turn already emitted visible final answer text; mailbox
    /// messages should remain queued for a later turn.
    NextTurn,
}

impl Default for ActiveTurn {
    fn default() -> Self {
        Self {
            task: None,
            turn_state: Arc::new(Mutex::new(TurnState::default())),
            terminal: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TaskKind {
    Regular,
    Review,
    Compact,
}

pub(crate) struct RunningTask {
    pub(crate) done: Arc<Notify>,
    /// Level-triggered completion state paired with `done`. `Notify` alone is
    /// edge-triggered and its retained permit can be consumed by an earlier
    /// finalizer before a fail-safe verifies that the worker dropped.
    pub(crate) worker_done: Arc<AtomicBool>,
    pub(crate) kind: TaskKind,
    pub(crate) task: Arc<dyn SessionTask>,
    pub(crate) cancellation_token: CancellationToken,
    pub(crate) auxiliary_cancellation_token: CancellationToken,
    pub(crate) auxiliary_tasks: JoinSet<()>,
    pub(crate) worker_abort_handle: AbortHandle,
    pub(crate) task_span: Span,
    pub(crate) turn_context: Arc<TurnContext>,
    pub(crate) _agent_execution_guard: Option<AgentExecutionGuard>,
}

#[derive(Debug)]
pub(crate) struct TurnTerminalCoordinator {
    turn_id: String,
    terminal_decision_gate: std::sync::Mutex<()>,
    claimed: AtomicBool,
    analytics_emission_claimed: AtomicBool,
    interaction_released: AtomicBool,
    completion_notify: Notify,
    interrupt_fence_state: AtomicU8,
    interrupt_resolution_notify: Notify,
    sampling_admission_gate: Arc<Mutex<()>>,
    tool_call_acceptance: Arc<ToolCallAcceptanceGate>,
    wake_generation: AtomicU64,
}

/// The interrupt durability fence is one state machine, not three independent
/// facts. In particular, terminal admission is legal only after the interrupted
/// output is durable (or its persistence attempt has definitively failed), while
/// provider sampling stays fenced until terminal cleanup releases the state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
enum InterruptFenceState {
    Open = 0,
    PendingPersistence = 1,
    OutputDurable = 2,
    PersistenceFailed = 3,
}

/// Serializes tool-call admission against terminal sealing. Timing observes
/// accepted calls, but it does not own this lifecycle decision.
#[derive(Debug, Default)]
pub(crate) struct ToolCallAcceptanceGate {
    sealed: std::sync::Mutex<bool>,
    process_handoff: CancellationToken,
}

impl ToolCallAcceptanceGate {
    pub(crate) fn try_accept(&self, accept: impl FnOnce() -> bool) -> bool {
        let sealed = self
            .sealed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !*sealed && accept()
    }

    /// End nested process observation, not the process or its output custody.
    /// A poll admitted before sealing can reach the collector after the seal.
    pub(crate) fn process_handoff(&self) -> &CancellationToken {
        &self.process_handoff
    }

    fn seal(&self, record_seal: impl FnOnce()) {
        let mut sealed = self
            .sealed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !*sealed {
            *sealed = true;
            self.process_handoff.cancel();
            record_seal();
        }
    }
}

#[derive(Debug)]
pub(crate) enum SamplingAdmission<T = ()> {
    Allowed(T),
    Fenced(SamplingGenerationId),
    Closed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TerminalWakeResult {
    Applied,
    PersistenceFailed,
    Stale,
}


impl InterruptFenceState {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::PendingPersistence,
            2 => Self::OutputDurable,
            3 => Self::PersistenceFailed,
            _ => Self::Open,
        }
    }

    fn is_fenced(self) -> bool {
        self != Self::Open
    }

    fn terminal_ready(self) -> bool {
        matches!(self, Self::OutputDurable | Self::PersistenceFailed)
    }
}

impl TurnTerminalCoordinator {

    pub(crate) fn new_with_tool_call_acceptance(
        turn_id: String,
        tool_call_acceptance: Arc<ToolCallAcceptanceGate>,
    ) -> Arc<Self> {
        Arc::new(Self {
            turn_id,
            terminal_decision_gate: std::sync::Mutex::new(()),
            claimed: AtomicBool::new(false),
            analytics_emission_claimed: AtomicBool::new(false),
            interaction_released: AtomicBool::new(false),
            completion_notify: Notify::new(),
            interrupt_fence_state: AtomicU8::new(InterruptFenceState::Open as u8),
            interrupt_resolution_notify: Notify::new(),
            sampling_admission_gate: Arc::new(Mutex::new(())),
            tool_call_acceptance,
            wake_generation: AtomicU64::new(1),
        })
    }

    pub(crate) fn seal_tool_call_acceptance(&self, timing: &crate::turn_timing::TurnTimingState) {
        self.tool_call_acceptance
            .seal(|| timing.record_tool_call_acceptance_closed());
    }

    pub(crate) fn turn_id(&self) -> &str {
        &self.turn_id
    }

    pub(crate) fn wake_generation_id(&self) -> SamplingGenerationId {
        SamplingGenerationId(format!(
            "terminal-{}-{}",
            self.turn_id,
            self.wake_generation.load(Ordering::Acquire)
        ))
    }


    fn wake_generation_matches(&self, expected: &SamplingGenerationId) -> bool {
        &self.wake_generation_id() == expected
    }

    pub(crate) fn try_claim(self: &Arc<Self>) -> Option<TurnTerminalPermit> {
        self.try_claim_with_worker_state(false)
    }

    /// A stopped worker cannot finish a still-pending interrupt persistence
    /// barrier. Resolve that abandoned barrier as failed while atomically
    /// claiming finalization, without changing an established durable result.
    pub(crate) fn try_claim_after_worker_finished(self: &Arc<Self>) -> Option<TurnTerminalPermit> {
        self.try_claim_with_worker_state(true)
    }

    fn try_claim_with_worker_state(
        self: &Arc<Self>,
        worker_finished: bool,
    ) -> Option<TurnTerminalPermit> {
        let _decision = self
            .terminal_decision_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut interrupt_fence = self.interrupt_fence_state();
        if worker_finished && interrupt_fence == InterruptFenceState::PendingPersistence {
            interrupt_fence = InterruptFenceState::PersistenceFailed;
            self.interrupt_fence_state
                .store(interrupt_fence as u8, Ordering::Release);
            self.interrupt_resolution_notify.notify_waiters();
        }
        if interrupt_fence.is_fenced() && !interrupt_fence.terminal_ready() {
            return None;
        }
        self.claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(TurnTerminalPermit {
            coordinator: Arc::clone(self),
            cleanup_completed: false,
        })
    }

    pub(crate) fn interaction_released(&self) -> bool {
        self.interaction_released.load(Ordering::Acquire)
    }

    pub(crate) fn mark_interaction_released(&self) {
        self.interaction_released.store(true, Ordering::Release);
        self.completion_notify.notify_waiters();
    }


    /// Deliver an interruption while admission is locked, fencing only an
    /// accepted delivery before its consumer can claim terminal completion.
    pub(crate) async fn mark_interrupt_pending_if(&self, accept: impl FnOnce() -> bool) -> bool {
        let _admission_gate = self.sampling_admission_gate.lock().await;
        let _decision = self
            .terminal_decision_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.claimed.load(Ordering::Acquire) || self.interaction_released() || !accept() {
            return false;
        }
        self.wake_generation.fetch_add(1, Ordering::AcqRel);
        self.interrupt_fence_state.store(
            InterruptFenceState::PendingPersistence as u8,
            Ordering::Release,
        );
        // An older generation is stale now, even while this output is still pending.
        self.interrupt_resolution_notify.notify_waiters();
        true
    }

    pub(crate) async fn acquire_sampling_admission(&self) -> SamplingAdmission<OwnedMutexGuard<()>> {
        let guard = Arc::clone(&self.sampling_admission_gate).lock_owned().await;
        self.sampling_admission_with(guard)
    }

    pub(crate) fn sampling_admission(&self) -> SamplingAdmission {
        self.sampling_admission_with(())
    }

    fn sampling_admission_with<T>(&self, permit: T) -> SamplingAdmission<T> {
        let _decision = self
            .terminal_decision_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.interrupt_fence_state().is_fenced() {
            // Tie the refusal to this generation, not a later interrupt that
            // might advance it before the caller starts waiting.
            SamplingAdmission::Fenced(self.wake_generation_id())
        } else if self.claimed.load(Ordering::Acquire) || self.interaction_released() {
            SamplingAdmission::Closed
        } else {
            SamplingAdmission::Allowed(permit)
        }
    }

    pub(crate) fn interrupt_pending(&self) -> bool {
        self.interrupt_fence_state().is_fenced()
    }

    /// Open terminal admission after the interrupted tool output has crossed
    /// its durability barrier. Sampling remains fenced until cleanup.
    pub(crate) fn mark_interrupt_output_durable(
        &self,
        expected_generation: &SamplingGenerationId,
    ) -> TerminalWakeResult {
        let _decision = self
            .terminal_decision_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.wake_generation_matches(expected_generation) {
            return TerminalWakeResult::Stale;
        }
        if self.interrupt_fence_state() == InterruptFenceState::PendingPersistence {
            self.interrupt_fence_state
                .store(InterruptFenceState::OutputDurable as u8, Ordering::Release);
        }
        self.interrupt_resolution_notify.notify_waiters();
        TerminalWakeResult::Applied
    }

    pub(crate) fn mark_interrupt_persistence_failed(
        &self,
        expected_generation: &SamplingGenerationId,
    ) -> TerminalWakeResult {
        let _decision = self
            .terminal_decision_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.wake_generation_matches(expected_generation) {
            return TerminalWakeResult::Stale;
        }
        if self.interrupt_fence_state() == InterruptFenceState::PendingPersistence {
            self.interrupt_fence_state.store(
                InterruptFenceState::PersistenceFailed as u8,
                Ordering::Release,
            );
        }
        self.interrupt_resolution_notify.notify_waiters();
        TerminalWakeResult::Applied
    }

    pub(crate) async fn wait_for_interrupt_resolution(
        &self,
        expected_generation: &SamplingGenerationId,
    ) -> TerminalWakeResult {
        loop {
            let notified = self.interrupt_resolution_notify.notified();
            {
                // A newer interrupt's durable result cannot resolve an obsolete waiter.
                let _decision = self
                    .terminal_decision_gate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !self.wake_generation_matches(expected_generation) {
                    return TerminalWakeResult::Stale;
                }
                match self.interrupt_fence_state() {
                    InterruptFenceState::PendingPersistence => {}
                    InterruptFenceState::PersistenceFailed => {
                        return TerminalWakeResult::PersistenceFailed;
                    }
                    InterruptFenceState::Open | InterruptFenceState::OutputDurable => {
                        return TerminalWakeResult::Applied;
                    }
                }
            }
            notified.await;
        }
    }

    fn release_interrupt_fence(&self) {
        let _decision = self
            .terminal_decision_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.interrupt_fence_state
            .store(InterruptFenceState::Open as u8, Ordering::Release);
        self.interrupt_resolution_notify.notify_waiters();
    }

    fn interrupt_fence_state(&self) -> InterruptFenceState {
        InterruptFenceState::from_u8(self.interrupt_fence_state.load(Ordering::Acquire))
    }

    pub(crate) async fn wait_completed(&self) {
        loop {
            let notified = self.completion_notify.notified();
            if self.interaction_released() {
                return;
            }
            notified.await;
        }
    }








}

pub(crate) struct TurnTerminalPermit {
    coordinator: Arc<TurnTerminalCoordinator>,
    cleanup_completed: bool,
}

impl TurnTerminalPermit {
    /// Claims the single best-effort analytics attempt for this coordinator.
    /// This marker is process-local and intentionally is not durable across restarts.
    pub(crate) fn try_claim_analytics_emission(&self) -> bool {
        self.coordinator
            .analytics_emission_claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(crate) fn mark_interaction_released(&self) {
        self.coordinator.mark_interaction_released();
    }

    pub(crate) fn complete_cleanup(mut self) {
        self.coordinator
            .interaction_released
            .store(true, Ordering::Release);
        self.coordinator.completion_notify.notify_waiters();
        self.coordinator.release_interrupt_fence();
        self.cleanup_completed = true;
    }
}

impl Drop for TurnTerminalPermit {
    fn drop(&mut self) {
        if !self.cleanup_completed {
            let _decision = self
                .coordinator
                .terminal_decision_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.coordinator.claimed.store(false, Ordering::Release);
        }
    }
}

pub(crate) enum UserInputOutcome {
    /// Only a persisted native answer has a decision item identity.
    Response(RequestUserInputResponse, Option<String>),
    Dismissed,
}

type UserInputResponseSender = oneshot::Sender<std::io::Result<UserInputOutcome>>;

pub(crate) struct UserInputDismissal {
    question_id: String,
    index: u32,
    label: String,
}

impl UserInputDismissal {
    pub(crate) fn append_to(question: &mut RequestUserInputQuestion) -> Option<Self> {
        let options = question.options.as_mut()?;
        // Keep every artifact label selectable even when it matches the usual
        // dismissal label. Native clients may match display choices by label.
        let base = "Dismiss picker";
        let mut label = base.to_owned();
        let mut suffix = 2;
        while options.iter().any(|option| option.label.trim() == label) {
            label = format!("{base} ({suffix})");
            suffix += 1;
        }
        let index = u32::try_from(options.len()).ok()?;
        options.push(RequestUserInputQuestionOption {
            label: label.clone(),
            description: "Close without selecting or running anything.".to_owned(),
        });
        Some(Self {
            question_id: question.id.clone(),
            index,
            label,
        })
    }

    pub(crate) fn proves_dismissal(&self, reply: &RequestUserInputResponse) -> bool {
        !reply.interrupted
            && matches!(reply.disposition, None | Some(RequestUserInputDisposition::Answered))
            && reply.answers.len() == 1
            && reply.answers.get(&self.question_id).is_some_and(|answer| {
                answer.selected_option_index == Some(self.index)
                    && matches!(answer.answers.as_slice(), [label] if label == &self.label)
            })
    }

    pub(crate) fn is_dismissal_candidate(&self, reply: &RequestUserInputResponse) -> bool {
        reply.answers.get(&self.question_id).is_some_and(|answer| {
            answer.selected_option_index == Some(self.index)
                || answer.answers.contains(&self.label)
        })
    }
}

pub(crate) struct PendingUserInput {
    pub(crate) call_id: String,
    pub(crate) response_key: String,
    pub(crate) args: RequestUserInputArgs,
    pub(crate) dismissal: Option<UserInputDismissal>,
    pub(crate) tx_response: UserInputResponseSender,
}

/// Mutable state for a single turn.
#[derive(Default)]
pub(crate) struct TurnState {
    pending_approvals: HashMap<String, PendingApproval>,
    pending_request_permissions: HashMap<String, PendingRequestPermissions>,
    pending_user_input: HashMap<String, PendingUserInput>,
    user_input_request_counts: HashMap<String, usize>,
    pending_elicitations: HashMap<(String, RequestId), oneshot::Sender<ElicitationReply>>,
    pending_dynamic_tools: HashMap<String, (String, oneshot::Sender<DynamicToolOutcome>)>,
    pub(crate) pending_input: TurnInputQueue,
    /// Recovery copy of the currently inspected/recorded prefix. The turn
    /// finalizer owns its disposal or recovery after the recorder is quiescent.
    pub(crate) input_in_flight: InFlightTurnInput,
    mailbox_delivery_phase: MailboxDeliveryPhase,
    granted_permissions_by_approval_scope_id: HashMap<String, UriAdditionalPermissionProfile>,
    pub(crate) tool_calls: u64,
}

pub(crate) struct PendingRequestPermissions {
    pub(crate) tx_response: oneshot::Sender<RequestPermissionsResponse>,
    pub(crate) cancellation_token: Arc<CancellationToken>,
    pub(crate) requested_permissions: RequestPermissionProfile,
    pub(crate) cwd: AbsolutePathBuf,
    pub(crate) approval_scope_id: String,
}

impl TurnState {
    pub(crate) fn insert_pending_approval(
        &mut self,
        key: String,
        approval: PendingApproval,
    ) -> Option<PendingApproval> {
        self.pending_approvals.insert(key, approval)
    }

    pub(crate) fn remove_pending_approval(&mut self, key: &str) -> Option<PendingApproval> {
        self.pending_approvals.remove(key)
    }

    pub(crate) fn remove_pending_approval_if(
        &mut self,
        key: &str,
        predicate: impl FnOnce(&PendingApproval) -> bool,
    ) -> Option<PendingApproval> {
        if !self.pending_approvals.get(key).is_some_and(predicate) {
            return None;
        }
        self.remove_pending_approval(key)
    }

    pub(crate) fn remove_closed_pending_approval(&mut self, key: &str) {
        if self
            .pending_approvals
            .get(key)
            .is_some_and(PendingApproval::is_closed)
        {
            self.pending_approvals.remove(key);
        }
    }


    pub(crate) fn clear_pending_waiters(&mut self) {
        self.pending_approvals.clear();
        self.pending_request_permissions.clear();
        self.pending_user_input.clear();
        self.pending_elicitations.clear();
        self.pending_dynamic_tools.clear();
    }

    pub(crate) fn insert_pending_request_permissions(
        &mut self,
        key: String,
        pending_request_permissions: PendingRequestPermissions,
    ) -> Option<PendingRequestPermissions> {
        self.pending_request_permissions
            .insert(key, pending_request_permissions)
    }


    pub(crate) fn remove_pending_request_permissions(
        &mut self,
        key: &str,
    ) -> Option<PendingRequestPermissions> {
        self.pending_request_permissions.remove(key)
    }

    pub(crate) fn remove_pending_request_permissions_if_same(
        &mut self,
        key: &str,
        cancellation_token: &Arc<CancellationToken>,
    ) {
        if self
            .pending_request_permissions
            .get(key)
            .is_some_and(|pending| Arc::ptr_eq(&pending.cancellation_token, cancellation_token))
        {
            self.pending_request_permissions.remove(key);
        }
    }

    pub(crate) fn insert_pending_user_input(
        &mut self,
        key: String,
        pending: PendingUserInput,
    ) -> Option<UserInputResponseSender> {
        let count = self
            .user_input_request_counts
            .entry(key.clone())
            .or_default();
        *count = count.saturating_add(1);
        self.pending_user_input
            .insert(key, pending)
            .map(|pending| pending.tx_response)
    }

    pub(crate) fn remove_matching_user_input(
        &mut self,
        key: &str,
        reply_id: &str,
        call_id: Option<&str>,
    ) -> Option<PendingUserInput> {
        let pending = self.pending_user_input.get(key)?;
        let matches = match call_id {
            Some(call_id) => reply_id == key && call_id == pending.call_id,
            None => reply_id == pending.response_key
                || (reply_id == key && self.user_input_request_counts.get(key) == Some(&1)),
        };
        if matches {
            self.pending_user_input.remove(key)
        } else {
            None
        }
    }

    pub(crate) fn remove_closed_pending_user_input(&mut self, key: &str) {
        if self
            .pending_user_input
            .get(key)
            .is_some_and(|pending| pending.tx_response.is_closed())
        {
            self.pending_user_input.remove(key);
        }
    }


    pub(crate) fn insert_pending_elicitation(
        &mut self,
        server_name: String,
        request_id: RequestId,
        tx: oneshot::Sender<ElicitationReply>,
    ) -> Option<oneshot::Sender<ElicitationReply>> {
        self.pending_elicitations
            .insert((server_name, request_id), tx)
    }

    pub(crate) fn remove_pending_elicitation(
        &mut self,
        server_name: &str,
        request_id: &RequestId,
    ) -> Option<oneshot::Sender<ElicitationReply>> {
        self.pending_elicitations
            .remove(&(server_name.to_string(), request_id.clone()))
    }

    pub(crate) fn try_insert_pending_dynamic_tool(
        &mut self,
        key: String,
        turn_id: String,
        tx: oneshot::Sender<DynamicToolOutcome>,
    ) -> Result<(), oneshot::Sender<DynamicToolOutcome>> {
        match self.pending_dynamic_tools.entry(key) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert((turn_id, tx));
                Ok(())
            }
            std::collections::hash_map::Entry::Occupied(_) => Err(tx),
        }
    }

    pub(crate) fn remove_pending_dynamic_tool(
        &mut self,
        key: &str,
        turn_id: &str,
    ) -> Option<oneshot::Sender<DynamicToolOutcome>> {
        if self
            .pending_dynamic_tools
            .get(key)
            .is_some_and(|(owner, _)| owner == turn_id)
        {
            self.pending_dynamic_tools
                .remove(key)
                .map(|(_, sender)| sender)
        } else {
            None
        }
    }

    pub(crate) fn remove_closed_pending_dynamic_tool(&mut self, key: &str) {
        if self
            .pending_dynamic_tools
            .get(key)
            .is_some_and(|(_, sender)| sender.is_closed())
        {
            self.pending_dynamic_tools.remove(key);
        }
    }


    pub(crate) fn accept_mailbox_delivery_for_current_turn(&mut self) {
        self.set_mailbox_delivery_phase(MailboxDeliveryPhase::CurrentTurn);
    }

    pub(crate) fn accepts_mailbox_delivery_for_current_turn(&self) -> bool {
        self.mailbox_delivery_phase == MailboxDeliveryPhase::CurrentTurn
    }

    pub(crate) fn set_mailbox_delivery_phase(&mut self, phase: MailboxDeliveryPhase) {
        self.mailbox_delivery_phase = phase;
    }

    pub(crate) fn record_granted_permissions(
        &mut self,
        approval_scope_id: &str,
        permissions: UriAdditionalPermissionProfile,
    ) {
        let granted_permissions = merge_uri_permission_profiles(
            self.granted_permissions_by_approval_scope_id
                .get(approval_scope_id),
            Some(&permissions),
        );
        if let Some(granted_permissions) = granted_permissions {
            self.granted_permissions_by_approval_scope_id
                .insert(approval_scope_id.to_string(), granted_permissions);
        }
    }

    pub(crate) fn granted_permissions(
        &self,
        approval_scope_id: &str,
    ) -> Option<UriAdditionalPermissionProfile> {
        self.granted_permissions_by_approval_scope_id
            .get(approval_scope_id)
            .cloned()
    }
}
