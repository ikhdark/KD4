//! Owns the failures of the native process behind an MCP stdio server.
//!
//! The texts reach users through MCP startup and shutdown errors, so they keep
//! the wording those errors have always had, including the name and code prefix.

/// Codes shown in front of a refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i64)]
pub(crate) enum RefusalCode {
    StartRefused = -32011,
    InvalidRequest = -32600,
    Internal = -32603,
}

impl std::fmt::Display for RefusalCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", *self as i64)
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum StdioProcessError {
    #[error("exec-server process start timed out")]
    StartTimedOut,
    #[error("exec-server protocol error: timed out confirming local process termination")]
    TerminationTimedOut,
    #[error("exec-server rejected request ({code}): {message}")]
    Refused { code: RefusalCode, message: String },
}

impl StdioProcessError {
    pub(crate) fn internal(message: String) -> Self {
        Self::Refused { code: RefusalCode::Internal, message }
    }

    pub(crate) fn stdin_closed() -> Self {
        Self::Refused {
            code: RefusalCode::InvalidRequest,
            message: "stdin is closed; input was not accepted".to_string(),
        }
    }
}