//! Immutable instruction observation metadata. Acquisition remains in core.
use serde::{Deserialize, Serialize};
use std::sync::Arc;

const BLOCKED_RECOVERY_GUIDANCE: &str =
    "If recovery is blocked, pause only affected work and continue permitted independent work.";

pub fn instruction_recovery(action: &str) -> String {
    format!("{action} {BLOCKED_RECOVERY_GUIDANCE}")
}
const INSTRUCTIONS_REFRESHED: &str =
    "Result provenance: active_instruction_snapshot; freshness: global_snapshot_retained_project_files_refreshed_for_this_sampling_step.";
const INSTRUCTIONS_INCOMPLETE_READ: &str =
    "Result provenance: direct_file_read; freshness: incomplete_read_may_omit_instructions.";
const INSTRUCTIONS_CACHED: &str =
    "Result provenance: cached_observation; freshness: cached_may_be_stale.";
/// Frozen: the former session-snapshot claim that saved sessions carry.
const SAVED_SESSION_SNAPSHOT: &str =
    "Result provenance: active_instruction_snapshot; freshness: complete_session_snapshot_for_current_scope; project_files_not_rechecked_each_sampling_step.";

/// Freshness of the AGENTS.md observation attached to one sampling request.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentsMdFreshness {
    Refreshed,
    IncompleteRead,
    #[default]
    CachedFallback,
}

impl AgentsMdFreshness {
    pub const fn model_visible_description(self) -> &'static str {
        match self {
            Self::Refreshed => {
                INSTRUCTIONS_REFRESHED
            }
            Self::IncompleteRead => {
                INSTRUCTIONS_INCOMPLETE_READ
            }
            Self::CachedFallback => {
                INSTRUCTIONS_CACHED
            }
        }
    }

    /// Strip only known persisted provenance prefixes, including the former
    /// session-snapshot claim. Older rollouts must not turn that metadata into rules.
    pub fn strip_model_visible_description(self, text: &str) -> Option<&str> {
        text.strip_prefix(self.model_visible_description())
            .or_else(|| {
                (self == Self::Refreshed)
                    .then(|| text.strip_prefix(SAVED_SESSION_SNAPSHOT))
                    .flatten()
            })
            .and_then(|text| text.strip_prefix("\n\n"))
    }
}

#[derive(Clone)]
pub struct RepositoryStableContextBundle {
    pub identity: [u8; 32],
    pub rendered: Arc<str>,
    pub reused: bool,
    pub semantic_replacement: bool,
    pub source_snapshot: Option<Arc<serde_json::Value>>,
}

impl RepositoryStableContextBundle {
    pub fn metadata(&self) -> ([u8; 32], bool, bool) {
        (self.identity, self.reused, self.semantic_replacement)
    }

    pub fn as_cached(&self) -> Self {
        Self {
            identity: self.identity,
            rendered: Arc::clone(&self.rendered),
            reused: true,
            semantic_replacement: false,
            source_snapshot: self.source_snapshot.clone(),
        }
    }
}
