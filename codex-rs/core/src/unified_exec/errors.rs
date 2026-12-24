use crate::tools::command_output_artifact::RawOutputArtifact;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_utils_path_uri::PathUri;
use thiserror::Error;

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
    #[error("Unified exec process failed: {message}")]
    ProcessFailed { message: String },
    #[error("Unified exec process failed: {message}")]
    ProcessFailedWithOutput {
        message: String,
        output: Box<crate::tools::context::ExecCommandToolOutput>,
    },
    #[error(
        "command completed with exit code {exit_code}; tool-history persistence failed: {message}. Do not repeat completed effects"
    )]
    ToolHistoryPersistence {
        message: String,
        exit_code: i32,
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
    #[error("stdin chunk contains {actual} bytes; limit is {limit} bytes; input was not accepted")]
    StdinInputTooLarge { actual: usize, limit: usize },
    #[error(
        "stdin is closed for this session; input was not delivered. Start commands needing input with pipe_stdin=true or tty=true. A closed pipe cannot be reopened; rerunning may repeat effects."
    )]
    StdinClosed,
    #[error("stdin close was not confirmed: {message}; closing again is safe, but do not resend input")]
    CloseStdin { message: String },
    #[error("missing command line for unified exec request")]
    MissingCommandLine,
    #[error("Command denied by sandbox: {message}")]
    SandboxDenied {
        message: String,
        output: Box<ExecToolCallOutput>,
        raw_output_artifact: Option<RawOutputArtifact>,
    },
    #[error("{path} is not valid on {}", std::env::consts::OS)]
    ForeignPath { path: PathUri },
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

    pub(crate) fn sandbox_denied(message: String, output: ExecToolCallOutput) -> Self {
        Self::SandboxDenied {
            message,
            output: Box::new(output),
            raw_output_artifact: None,
        }
    }

}
