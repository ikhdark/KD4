//! The tool invocation: its source, its payload identity, its shared diff tracker.

mod aborted_output;
mod direct_limit;
mod dispatch;
mod effect_recovery;
mod encoded_size;
mod exact_delivery;
mod exec_output;
mod exec_projection;
mod exec_receipt;
mod exec_recovery;
mod exec_result;
mod exec_signal;
mod function_output;
mod mcp_output;
mod output_encoding;
mod patch_output;
mod tool_search_output;

pub use codex_tools::ToolOutput;
pub use codex_tools::ToolPayload;

use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::turn_diff_tracker::TurnDiffTracker;
use codex_code_mode::CancellationCause;
use codex_tools::ToolName;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

pub(crate) use dispatch::ToolDispatchAbort;
pub(crate) use dispatch::ToolDispatchSettlement;
pub(crate) use dispatch::ToolDispatchState;
pub(crate) use crate::tools::context::effect_recovery::ToolEffectRecovery;
pub(crate) use function_output::FunctionToolFailureOutput;
pub use function_output::FunctionToolOutput;
pub use crate::tools::context::tool_search_output::ToolSearchOutput;
pub use mcp_output::McpToolOutput;
pub use patch_output::ApplyPatchToolOutput;
pub use aborted_output::AbortedToolOutput;
pub use exec_result::ExecCommandToolOutput;
pub use exec_result::ExecSessionCapabilities;
pub use exec_result::ExecSilenceObservation;
pub(crate) use aborted_output::HandlerDisposition;
pub(crate) use crate::tools::parallel::required_terminal::RequiredToolTerminalCause;
pub(crate) use direct_limit::RESULT_TOKEN_CEILING;
pub(crate) use direct_limit::direct_projection_limit;
pub(crate) use encoded_size::encoded_size_at_most;
pub(crate) use exact_delivery::deliver_exact_or_retain;
pub(crate) use exact_delivery::ensure_exact_model_delivery;
pub(crate) use exact_delivery::exact_or_retained_output_schema;
pub(crate) use exec_result::QUIET_SUCCESS_SUMMARY;
pub(crate) use exec_result::executor_sandbox_denial_failure;
pub(crate) use exec_result::windows_abnormal_exit_notice;
pub(crate) use output_encoding::ExecOutputEncoding;
use function_output::function_tool_response;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

pub(crate) fn boxed_tool_output<T>(output: T) -> Box<dyn ToolOutput>
where
    T: ToolOutput + 'static,
{
    Box::new(output)
}

pub type SharedTurnDiffTracker = Arc<Mutex<TurnDiffTracker>>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolCallSource {
    Direct,
    CodeMode {
        /// Runtime cell that issued the nested tool request.
        cell_id: String,
        /// Model-visible `functions.exec` call that owns the runtime cell.
        parent_call_id: Option<String>,
        /// Code-mode's per-cell tool invocation id. This is useful for
        /// debugging the JS/runtime bridge, but it is not the Codex tool call id
        /// because the runtime id only needs to be unique within one cell.
        runtime_tool_call_id: String,
        /// Instant the runtime's wrapper timeout fires for this nested call, on
        /// this process's clock.
        ///
        /// A handler that waits should complete cooperatively before it and
        /// return a resumable result, because the wrapper's own expiry drops
        /// the handler's future and no recovery can reach the cell. Every stage
        /// before observation — dispatch, hooks, lock acquisition, startup — is
        /// already charged against it. `None` when the runtime supplied none.
        nested_deadline: Option<std::time::Instant>,
        /// Write-once record of why this call's cancellation token fired.
        ///
        /// Read only when reporting a cancelled call, so a runtime deadline, a
        /// turn shutdown, and a user interrupt stay distinguishable instead of
        /// all reading as "aborted by user".
        cancellation_cause: Option<Arc<codex_code_mode::CancellationCauseCell>>,
    },
}

impl ToolCallSource {
    /// Remaining nested budget, or `None` for a call with no wrapper deadline.
    pub(crate) fn nested_deadline(&self) -> Option<std::time::Instant> {
        match self {
            Self::Direct => None,
            Self::CodeMode {
                nested_deadline, ..
            } => *nested_deadline,
        }
    }

    /// Why this call was cancelled, when an origin recorded it.
    pub(crate) fn cancellation_cause(&self) -> Option<CancellationCause> {
        match self {
            Self::Direct => None,
            Self::CodeMode {
                cancellation_cause, ..
            } => cancellation_cause.as_ref()?.get().cloned(),
        }
    }
}

#[derive(Clone)]
pub struct ToolInvocation {
    pub session: Arc<Session>,
    pub(crate) step_context: Arc<StepContext>,
    pub cancellation_token: CancellationToken,
    pub tracker: SharedTurnDiffTracker,
    pub call_id: String,
    pub tool_name: ToolName,
    pub source: ToolCallSource,
    pub payload: ToolPayload,
}

pub use codex_code_mode::command_outcome::{ExecObservationReason, ExecShutdownStatus};

mod mixed_search;
pub(super) mod semantic_evidence;
pub(crate) use mixed_search::{BoundSearch, CommandExitEvidence};
pub(crate) use semantic_evidence::*;
