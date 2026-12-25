//! Holds the history a session starts from.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use crate::ThreadId;
use crate::capabilities::SelectedCapabilityRoot;
use crate::dynamic_tools::DynamicToolSpec;
use crate::default_instructions::BaseInstructions;
use super::SessionMeta;
use super::source::SessionSource;
use super::source::ThreadSource;
use super::super::RolloutItem;

/// Identity and capture time of a diagnostic observation. Physical record
/// timestamps on forks are independent of the observation's origin.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct DiagnosticOrigin {
    #[schemars(with = "String")]
    pub id: uuid::Uuid,
    pub thread_id: ThreadId,
    #[schemars(with = "String")]
    pub timestamp: chrono::DateTime<chrono::Utc>,
    /// Original harness event ID. Startup and submission events can have non-turn IDs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    /// Known turn owner, distinct from startup or submission event IDs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// Logical request that emitted this call, independent of physical retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_request_id: Option<String>,
    /// Present only when the producer knows the physical model attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_attempt_id: Option<String>,
    /// Root startup attempt of a reconnect; not a model transport attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_mcp_startup_attempt_id: Option<String>,
}

impl DiagnosticOrigin {
    pub fn new(thread_id: ThreadId, timestamp: chrono::DateTime<chrono::Utc>) -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            thread_id,
            timestamp,
            event_id: None,
            turn_id: None,
            sampling_request_id: None,
            physical_attempt_id: None,
            parent_mcp_startup_attempt_id: None,
        }
    }
}

/// Sparse provenance keyed by zero-based index in the associated replay items.
/// Synthetic notices and unknown or malformed origins do not occupy entries.
pub type DiagnosticOrigins = BTreeMap<usize, DiagnosticOrigin>;

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
pub struct ResumedHistory {
    pub conversation_id: ThreadId,
    pub history: Arc<Vec<RolloutItem>>,
    pub rollout_path: Option<PathBuf>,
    #[serde(skip)]
    #[schemars(skip)]
    #[ts(skip)]
    pub diagnostic_origins: DiagnosticOrigins,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
pub enum InitialHistory {
    #[serde(rename = "New")]
    New,
    #[serde(rename = "Cleared")]
    Cleared,
    #[serde(rename = "Resumed")]
    Resumed(ResumedHistory),
    #[serde(rename = "Forked")]
    Forked(Vec<RolloutItem>),
}

impl InitialHistory {

    pub fn forked_from_id(&self) -> Option<ThreadId> {
        match self {
            InitialHistory::New | InitialHistory::Cleared => None,
            InitialHistory::Resumed(resumed) => {
                resumed.history.iter().find_map(|item| match item {
                    RolloutItem::SessionMeta(meta_line) => meta_line.meta.forked_from_id,
                    _ => None,
                })
            }
            InitialHistory::Forked(items) => items.iter().find_map(|item| match item {
                RolloutItem::SessionMeta(meta_line) => Some(meta_line.meta.id),
                _ => None,
            }),
        }
    }

    pub fn session_cwd(&self) -> Option<PathBuf> {
        self.get_session_meta().map(|meta| meta.cwd.clone())
    }

    pub fn get_rollout_items(&self) -> &[RolloutItem] {
        match self {
            InitialHistory::New | InitialHistory::Cleared => &[],
            InitialHistory::Resumed(resumed) => &resumed.history,
            InitialHistory::Forked(items) => items,
        }
    }


    pub fn get_base_instructions(&self) -> Option<BaseInstructions> {
        // Keep first-present semantics when historical metadata omits this field.
        self.get_rollout_items().iter().find_map(|item| match item {
            RolloutItem::SessionMeta(meta_line) => meta_line.meta.base_instructions.clone(),
            _ => None,
        })
    }

    pub fn get_dynamic_tools(&self) -> Option<Vec<DynamicToolSpec>> {
        self.get_rollout_items().iter().find_map(|item| match item {
            RolloutItem::SessionMeta(meta_line) => meta_line.meta.dynamic_tools.clone(),
            _ => None,
        })
    }

    pub fn get_selected_capability_roots(&self) -> Vec<SelectedCapabilityRoot> {
        self.get_session_meta()
            .map(|meta| meta.selected_capability_roots.clone())
            .unwrap_or_default()
    }


    pub fn get_resumed_session_sources(&self) -> Option<(SessionSource, Option<ThreadSource>)> {
        let meta = self.get_resumed_session_meta()?;
        Some((meta.source.clone(), meta.thread_source.clone()))
    }

    pub fn get_resumed_thread_source(&self) -> Option<ThreadSource> {
        self.get_resumed_session_meta()
            .and_then(|meta| meta.thread_source.clone())
    }

    pub fn get_session_originator(&self) -> Option<String> {
        self.get_session_meta()
            .map(|meta| meta.originator.clone())
            .filter(|originator| !originator.is_empty())
    }

    pub fn get_resumed_parent_thread_id(&self) -> Option<ThreadId> {
        self.get_resumed_session_meta()
            .and_then(|meta| meta.parent_thread_id)
    }

    fn get_session_meta(&self) -> Option<&SessionMeta> {
        self.get_rollout_items().iter().find_map(|item| match item {
            RolloutItem::SessionMeta(meta_line) => Some(&meta_line.meta),
            _ => None,
        })
    }

    fn get_resumed_session_meta(&self) -> Option<&SessionMeta> {
        match self {
            InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_) => None,
            InitialHistory::Resumed(resumed) => {
                resumed.history.iter().find_map(|item| match item {
                    RolloutItem::SessionMeta(meta_line) => Some(&meta_line.meta),
                    _ => None,
                })
            }
        }
    }
}
