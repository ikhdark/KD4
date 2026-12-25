//! Turn-scoped state and active turn metadata scaffolding.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::task::AbortHandle;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::Span;

use codex_protocol::dynamic_tools::DynamicToolOutcome;
use codex_protocol::request_permissions::UriAdditionalPermissionProfile;
use rmcp::model::RequestId;
use tokio::sync::oneshot;

use super::permission_grants::PermissionGrants;
use crate::agent::control::AgentExecutionGuard;
use crate::session::InFlightTurnInput;
use crate::session::PendingApproval;
use crate::session::TurnInputQueue;
use crate::session::turn_context::TurnContext;
use crate::tasks::SessionTask;
use crate::state::pending_requests::ElicitationReply;
use crate::state::pending_requests::PendingRequestPermissions;
use crate::state::pending_requests::PendingUserInput;
use crate::state::terminal_claim::TurnTerminalCoordinator;

/// Metadata about the currently running turn.
pub(crate) struct ActiveTurn {
    /// Retained by both parts of every steer through terminal transfer.
    pub(crate) steering_stop: CancellationToken,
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
            steering_stop: CancellationToken::new(),
            task: None,
            turn_state: Arc::new(Mutex::new(TurnState::default())),
            terminal: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TaskKind {
    Regular,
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

/// Mutable state for a single turn.
#[derive(Default)]
pub(crate) struct TurnState {
    pub(super) pending_approvals: HashMap<String, PendingApproval>,
    pub(super) pending_request_permissions: HashMap<String, PendingRequestPermissions>,
    pub(super) pending_user_input: HashMap<String, PendingUserInput>,
    pub(super) user_input_request_counts: HashMap<String, usize>,
    pub(super) pending_elicitations: HashMap<(String, RequestId), oneshot::Sender<ElicitationReply>>,
    pub(super) pending_dynamic_tools: HashMap<String, (String, oneshot::Sender<DynamicToolOutcome>)>,
    pub(crate) pending_input: TurnInputQueue,
    /// Recovery copy of the currently inspected/recorded prefix. The turn
    /// finalizer owns its disposal or recovery after the recorder is quiescent.
    pub(crate) input_in_flight: InFlightTurnInput,
    mailbox_delivery_phase: MailboxDeliveryPhase,
    permission_grants: PermissionGrants,
    pub(crate) tool_calls: u64,
}

impl TurnState {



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
        self.permission_grants.record(approval_scope_id, &permissions);
    }

    pub(crate) fn granted_permissions(
        &self,
        approval_scope_id: &str,
    ) -> Option<UriAdditionalPermissionProfile> {
        self.permission_grants.get(approval_scope_id)
    }
}
