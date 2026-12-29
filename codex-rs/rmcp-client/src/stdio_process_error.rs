//! Owns the failures of the native process behind an MCP stdio server. Users
//! read them in MCP startup and shutdown errors, behind the server's name.

#[derive(Debug, thiserror::Error)]
pub(crate) enum StdioProcessError {
    #[error("process start timed out")]
    StartTimedOut,
    #[error("timed out confirming process termination")]
    TerminationTimedOut,
    #[error("stdin is closed; input was not accepted")]
    StdinClosed,
    #[error("{0}")]
    Failed(String),
}
