//! Owns the session interface between a turn and its Code Mode runtime.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use tokio::sync::oneshot;

use crate::CancellationCause;
use crate::CodeModeNestedToolCall;
use crate::ExecuteRequest;
use crate::NestedCancellation;
use crate::RuntimeResponse;
use crate::WaitOutcome;
use crate::WaitRequest;

pub type CodeModeSessionResultFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, String>> + Send + 'a>>;
pub type CellStartFuture<'a> =
    Pin<Box<dyn Future<Output = Result<StartedCell, CellStartError>> + Send + 'a>>;
pub type CodeModeSessionProviderFuture<'a> =
    CodeModeSessionResultFuture<'a, Arc<dyn CodeModeSession>>;
pub type ToolInvocationFuture<'a> =
    Pin<Box<dyn Future<Output = Result<JsonValue, String>> + Send + 'a>>;

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct CellId(String);

impl CellId {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for CellId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for CellId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A session-owned cell and its one-shot initial response receiver.
///
/// Dropping this handle or its response future only drops the receiver; it does
/// not request termination. Retain `cell_id` before consuming the handle when
/// recovery may require `wait` or `terminate`. The session remains responsible
/// for the cell until completion, termination, or session shutdown.
pub struct StartedCell {
    pub cell_id: CellId,
    initial_response: CodeModeSessionResultFuture<'static, RuntimeResponse>,
}

fn initial_response_lost(_: oneshot::error::RecvError) -> String {
    RUNTIME_ENDED.to_string()
}

impl StartedCell {
    pub fn from_result_receiver(
        cell_id: CellId,
        initial_response_rx: oneshot::Receiver<Result<RuntimeResponse, String>>,
    ) -> Self {
        Self::from_result_future(
            cell_id,
            Box::pin(async move { initial_response_rx.await.map_err(initial_response_lost)? }),
        )
    }

    /// Keeps observation custody in the returned handle, without a forwarding task.
    pub fn from_result_future(
        cell_id: CellId,
        initial_response: CodeModeSessionResultFuture<'static, RuntimeResponse>,
    ) -> Self {
        Self { cell_id, initial_response }
    }

    /// An error reports response-delivery or runtime failure, not proof that the
    /// cell never ran. Do not replay side-effecting work based on this error alone.
    pub async fn initial_response(self) -> Result<RuntimeResponse, String> {
        self.initial_response.await
    }
}

/// Why starting a cell returned none.
#[derive(Debug, PartialEq, Eq)]
pub enum CellStartError {
    /// The host that ran the session's earlier cells exited. This cell did not run.
    RuntimeReplaced,
    /// Refused before any of it could run.
    NotStarted(String),
    /// Submitted, but its start was never confirmed. The cell may have run.
    Unconfirmed(String),
}

impl fmt::Display for CellStartError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::RuntimeReplaced => RUNTIME_REPLACED_NOTICE,
            Self::NotStarted(message) | Self::Unconfirmed(message) => message,
        })
    }
}

/// Host callbacks used by a code-mode session while cells are executing.
pub trait CodeModeSessionDelegate: Send + Sync {
    /// Invokes a nested tool.
    ///
    /// `cancellation` pairs the token with the write-once record of why it
    /// fired, so a delegate that reports a cancelled call can say which origin
    /// stopped it instead of attributing every cancellation to the user.
    fn invoke_tool<'a>(
        &'a self,
        invocation: CodeModeNestedToolCall,
        cancellation: NestedCancellation,
    ) -> ToolInvocationFuture<'a>;

    /// Reports a local nested response that settled the waiting module promise.
    ///
    /// The instants are process-local. Remote or unsupported delegates can
    /// leave this as a no-op; this callback is not part of the wire protocol.
    fn nested_parent_joined(
        &self,
        _cell_id: &CellId,
        _runtime_tool_call_id: &str,
        _suspended_at: Instant,
        _resumed_at: Instant,
    ) {
    }

    fn nested_parent_unavailable(&self, _cell_id: &CellId, _call: &str, _reason: crate::host::NestedParentGap) {}

    /// Releases delegate state associated with a cell after it reaches a terminal state.
    ///
    /// This is not a join of all delegate futures: remote callbacks may still be
    /// unwinding after their cancellation tokens and response delivery are revoked.
    /// Cleanup must tolerate those late callbacks without recreating live cell state.
    fn cell_closed(&self, cell_id: &CellId);
}

/// A durable code-mode session owned by one Codex thread.
///
/// Cells executed in the same session share stored values. Separate sessions
/// must keep those values isolated. Implementations may execute cells
/// in-process or remotely.
///
/// The session owns admitted work independently of the futures observing it.
/// Dropping an operation future or receiving an error does not establish that
/// execution had no effects. Callers retain returned cell IDs for recovery and
/// use `shutdown` when abandoning the session, including after a start whose
/// outcome is unknown.
pub trait CodeModeSession: Send + Sync {
    /// Starts a cell and returns its identity before the initial response.
    /// Cancellation before this returns can race with admission; it is not a
    /// portable guarantee that the cell never started.
    fn execute<'a>(&'a self, request: ExecuteRequest) -> CellStartFuture<'a>;

    /// Attach the owner's snapshot on normal execution. Remote implementations
    /// can defer this choice until negotiating with the actual host generation.
    /// Observes an existing cell. Dropping the observation does not terminate it
    /// or guarantee that output already consumed by that observation is replayed.
    fn wait<'a>(&'a self, request: WaitRequest) -> CodeModeSessionResultFuture<'a, WaitOutcome>;

    /// Requests termination with the caller's turn-interrupt cause, if known.
    /// Dropping this future is not confirmation of cleanup.
    fn terminate_with_interrupt_cause(
        &self,
        cell_id: CellId,
        interrupt_cause: Option<CancellationCause>,
    ) -> CodeModeSessionResultFuture<'_, WaitOutcome>;

    /// Shuts down session-owned work. Await this when relinquishing ownership;
    /// dropping the future alone does not establish that cleanup has finished.
    fn shutdown<'a>(&'a self) -> CodeModeSessionResultFuture<'a, ()>;
}

pub const HOST_QUEUE_FULL: &str = "code-mode host outgoing queue is full";
pub const RUNTIME_ENDED: &str = "exec runtime ended unexpectedly";
pub const REQUEST_CANCELLED: &str = "code-mode request cancelled";
pub const SESSION_SHUTTING_DOWN: &str = "code mode session is shutting down";

/// Only committed snapshots can survive host loss.
const RUNTIME_REPLACED_NOTICE: &str = concat!(
    "The Code Mode host process exited, so its runtime was replaced and this cell did not run. In-memory values were lost. ",
    "Eligible snapshots restore automatically; check notices and listKeys() for committed values. ",
    "Reconcile earlier in-flight effects before resuming; recover only missing state and retry this unstarted cell only if still needed.",
);

/// Starts the first output item of a cell whose doubled regex escapes the
/// runtime corrected. The cell did run; the item names each literal.
pub const REGEX_ESCAPES_CORRECTED_NOTICE: &str = "Regex escapes corrected before running: ";

/// Starts the item that lists what changed in files since this session last
/// read them in full. A read prints it by itself, before the cell's own output of it.
pub const SOURCE_CHANGES_NOTICE: &str = "Changed since this session last read it in full:";

/// Starts the error text of a cell that ended on a rejection nothing handled.
pub const UNHANDLED_REJECTION: &str = "Unhandled promise rejection: ";

/// Precedes the call that loads the text of a failed cell that had drafted an edit.
pub const EDIT_DRAFT_KEPT: &str = "This cell's text is kept for the next cell:";

/// Separates an error's text from the JSON evidence its helper attached.
pub const HELPER_EVIDENCE_HEADER: &str = "\nHelper evidence:\n";

/// The evidence kind of a `require_checks` failure.
pub const VERIFICATION_CHECKS: &str = "verification_checks";

/// Whether the cell ended because a check it made itself was not true.
pub fn is_failed_check(error_text: &str) -> bool {
    error_text
        .split_once(HELPER_EVIDENCE_HEADER)
        .and_then(|(_, evidence)| evidence.strip_prefix(r#"{"kind":""#)?.strip_prefix(VERIFICATION_CHECKS))
        .is_some_and(|rest| rest.starts_with('"'))
}

/// Creates code-mode sessions for Codex threads.
///
/// Implementations may share a remote host process across all sessions created
/// by one provider.
pub trait CodeModeSessionProvider: Send + Sync {
    /// Reports whether this provider can execute code without starting its host.
    fn availability(&self) -> Result<(), String> {
        Ok(())
    }

    fn create_session<'a>(
        &'a self,
        delegate: Arc<dyn CodeModeSessionDelegate>,
    ) -> CodeModeSessionProviderFuture<'a>;
}
