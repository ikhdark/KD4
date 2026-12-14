//! Persisted workspace observations, never an authority or freshness proof.
use serde::{Serialize, Deserialize};
pub use codex_command_analysis::git_dirs::resolve_git_dirs;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkspaceEvidenceIdentity {
    // These fingerprints combine independent observations. Equality is useful
    // for invalidation, but never proves current bytes or one coherent snapshot
    // against arbitrary external writers. Consumers must retain that scope.
    /// Repository discovery or capture failed. Unlike a proven non-Git `None`, this
    /// value never authorizes reuse, even when two failed captures are equal.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unavailable: bool,
    #[serde(default)]
    pub repository_root: Option<String>,
    pub head_identity: Option<String>,
    pub index_identity: Option<String>,
    pub worktree_identity: Option<String>,
}

impl PartialEq for WorkspaceEvidenceIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.unavailable == other.unavailable
            && self.repository_root == other.repository_root
            && self.head_identity == other.head_identity
            && self.index_identity == other.index_identity
            && self.worktree_identity == other.worktree_identity
    }
}

impl Eq for WorkspaceEvidenceIdentity {}
