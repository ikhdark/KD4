use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_protocol::user_input::UserInput;
use codex_utils_absolute_path::AbsolutePathBuf;

/// Host-owned local executor context visible to turn-input contributors.
#[derive(Debug, Clone)]
pub struct TurnInputEnvironment {
    /// Stable executor id used to scope capabilities and their filesystem access.
    pub environment_id: String,
    /// Effective native working directory for this turn.
    pub cwd: AbsolutePathBuf,
    /// Current permissions for local executor reads; never grants additional access.
    pub file_system_sandbox: codex_exec_server::FileSystemSandboxContext,
}

/// Turn facts supplied before the host records turn-local model input items.
///
/// The host owns this snapshot and lends it to each turn-input contributor for the duration of
/// dispatch. Contributors should clone only the fields they need to retain beyond that call.
#[derive(Debug, Clone)]
pub struct TurnInputContext {
    /// Host cutoff for this contribution; leave time to return partial results.
    pub contribution_deadline: std::time::Instant,
    /// Stable host-owned turn identifier.
    pub turn_id: String,
    /// User input submitted for this turn.
    pub user_input: Vec<UserInput>,
    /// Local executor for this turn, when ready.
    pub local_environment: Option<TurnInputEnvironment>,
    /// Selected capability roots that are ready in this step.
    pub ready_selected_capability_roots: Vec<SelectedCapabilityRoot>,
    pub bound_selected_capability_roots: Vec<codex_exec_server::ResolvedSelectedCapabilityRoot>,
    /// False when at least one selected root was not ready in this observation.
    pub selected_capability_roots_complete: bool,
}
