mod additional_context;
pub use additional_context::additional_context_rendered_bytes;
mod auto_compact_window;
mod permission_grants;
mod service;
mod session;
mod turn;
mod prompt_token_calibration;
mod context_baseline;
mod rate_limits;
mod terminal_claim;
mod pending_requests;

pub(crate) use additional_context::AdditionalContextStore;
pub(crate) use service::MCP_PROJECTION_GATE_OPEN;
pub(crate) use auto_compact_window::AutoCompactWindowIds;
pub(crate) use auto_compact_window::AutoCompactWindowSnapshot;
pub(crate) use auto_compact_window::FirstRequestInput;
pub(crate) use service::SessionServices;
pub(crate) use crate::state::context_baseline::ContextBaselineCandidate;
pub(crate) use crate::state::prompt_token_calibration::PromptTokenCalibration;
pub(crate) use session::SessionState;
pub(crate) use turn::ActiveTurn;
pub(crate) use crate::state::pending_requests::ElicitationReply;
pub(crate) use turn::MailboxDeliveryPhase;
pub(crate) use crate::state::pending_requests::PendingUserInput;
pub(crate) use turn::RunningTask;
pub(crate) use crate::state::terminal_claim::SamplingAdmission;
pub(crate) use turn::TaskKind;
pub(crate) use crate::state::terminal_claim::TerminalWakeResult;
pub(crate) use crate::state::terminal_claim::ToolCallAcceptanceGate;
pub(crate) use turn::TurnState;
pub(crate) use crate::state::terminal_claim::TurnTerminalCoordinator;
pub(crate) use crate::state::terminal_claim::TurnTerminalPermit;
pub(crate) use crate::state::pending_requests::UserInputDismissal;
pub(crate) use crate::state::pending_requests::UserInputOutcome;

fn lock_recovering_poison<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
