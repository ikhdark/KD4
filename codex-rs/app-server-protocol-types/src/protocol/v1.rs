//! The v1 namespace root: module declarations, re-exports and the GitSha re-export, as v2.rs already is for v2.

mod auth_status;
mod git_diff;
mod initialize;

pub use codex_protocol::protocol::GitSha;

pub use auth_status::GetAuthStatusParams;
pub use auth_status::GetAuthStatusResponse;
pub use git_diff::GitDiffToRemoteParams;
pub use git_diff::GitDiffToRemoteResponse;
pub use initialize::ClientInfo;
pub use initialize::InitializeCapabilities;
pub use initialize::InitializeParams;
pub use initialize::InitializeResponse;
