mod additional_context;
pub use additional_context::additional_context_rendered_bytes;
mod auto_compact_window;
mod permission_grants;
mod service;
mod session;
mod turn;

pub(crate) use additional_context::AdditionalContextStore;
pub(crate) use auto_compact_window::AutoCompactWindowIds;
pub(crate) use auto_compact_window::AutoCompactWindowSnapshot;
pub(crate) use service::SessionServices;
pub(crate) use session::ContextBaselineCandidate;
pub(crate) use session::PromptTokenCalibration;
pub(crate) use session::SessionState;
pub(crate) use turn::ActiveTurn;
pub(crate) use turn::ElicitationReply;
pub(crate) use turn::MailboxDeliveryPhase;
pub(crate) use turn::PendingRequestPermissions;
pub(crate) use turn::PendingUserInput;
pub(crate) use turn::RunningTask;
pub(crate) use turn::SamplingAdmission;
pub(crate) use turn::TaskKind;
pub(crate) use turn::TerminalWakeResult;
pub(crate) use turn::ToolCallAcceptanceGate;
pub(crate) use turn::TurnState;
pub(crate) use turn::TurnTerminalCoordinator;
pub(crate) use turn::TurnTerminalPermit;
pub(crate) use turn::UserInputDismissal;
pub(crate) use turn::UserInputOutcome;

fn lock_recovering_poison<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
