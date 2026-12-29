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

    /// Strip only the persisted provenance prefix; that metadata is not a rule.
    pub fn strip_model_visible_description(self, text: &str) -> Option<&str> {
        text.strip_prefix(self.model_visible_description())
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
