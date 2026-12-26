use codex_utils_path_uri::PathUri;
use thiserror::Error;

const PROCESS_FAILED: &str = "Unified exec process failed";

#[derive(Debug, Error)]
pub(crate) enum UnifiedExecError {
    #[error("Failed to create unified exec process: {message}")]
    CreateProcess {
        message: String,
        refusal: Option<std::io::ErrorKind>,
    },
    #[error("{message}")]
    LaunchInputRefused { message: String, kind: &'static str },
    #[error("{0}; validation command was not started")]
    StaleValidationRoot(crate::validation_task::ValidationAdmissionError),
    #[error("Command denied: {message}")]
    PermissionDenied { message: String },
    #[error("Command approval did not permit execution: {}", .0.message)]
    ApprovalRefused(Box<codex_protocol::tool_failure::ToolFailure>),
    /// Cancellation won before the request reached its launch boundary: no
    /// native spawn was attempted.
    #[error("unified exec cancelled before launch; the command was not started")]
    CancelledBeforeLaunch,
    #[error("unified exec process limit ({limit}) reached; all slots are active, reserved, or awaiting output recovery; command was not started")]
    ProcessCapacity { limit: usize },
    #[error("{PROCESS_FAILED}: {message}")]
    ProcessFailed { message: String },
    #[error("{PROCESS_FAILED}: {message}")]
    ProcessFailedWithOutput {
        message: String,
        output: Box<crate::tools::context::ExecCommandToolOutput>,
    },
    #[error(
        "command completed with exit code {}; tool-history persistence failed: {message}. Do not repeat completed effects",
        display_exit_code(*.exit_code)
    )]
    ToolHistoryPersistence {
        message: String,
        exit_code: Option<i32>,
        duration: std::time::Duration,
        event_call_id: Option<String>,
        output: Option<Box<crate::tools::context::ExecCommandToolOutput>>,
    },
    // The model is trained on `session_id`, but internally we track a `process_id`.
    #[error(
        "Process session_id {process_id} is not live. This does not establish whether the command completed; inspect recorded output and uncertain effects before rerunning it."
    )]
    UnknownProcessId { process_id: u32 },
    #[error("process {process_id} has exited; input was not delivered")]
    StdinProcessExited { process_id: u32 },
    #[error("{message}")]
    StdinModeRefused { message: &'static str },
    #[error("stdin admission deadline expired; no input was queued")]
    StdinQueueTimeout,
    #[error("{}", codex_utils_pty::stdin_chunk_too_large(.actual, .limit))]
    StdinInputTooLarge { actual: usize, limit: usize },
    #[error(
        "stdin is closed for this session; input was not delivered. Start commands needing input with pipe_stdin=true or tty=true. A closed pipe cannot be reopened; rerunning may repeat effects."
    )]
    StdinClosed,
    #[error("stdin close was not confirmed: {message}; closing again is safe, but do not resend input")]
    CloseStdin { message: String },
    #[error("missing command line for unified exec request")]
    MissingCommandLine,
    #[error("{path} is not valid on {}", std::env::consts::OS)]
    ForeignPath { path: PathUri },
}

fn display_exit_code(code: Option<i32>) -> String {
    code.map_or_else(|| "unavailable".to_string(), |code| code.to_string())
}

impl UnifiedExecError {
    pub(crate) fn create_process(message: String) -> Self {
        Self::CreateProcess {
            message,
            refusal: None,
        }
    }

    pub(crate) fn process_failed(message: String) -> Self {
        Self::ProcessFailed { message }
    }
}
