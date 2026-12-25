//! Owns loading a thread ledger with its bounded recovery loop.

use std::path::Path;

use super::journal_path;
use super::ledger_path;
use super::replay::ToolHistoryRecoverySource;
use crate::tool_history::persistence::legacy_directories::hydrate_legacy_artifact_directories;
use super::replay::load_tool_history_snapshot;
use crate::tool_history::persistence::repair::repair_failure;
use crate::tool_history::persistence::repair::repair_tool_history_snapshot;
use super::super::ToolHistoryState;
use super::super::operation_archive::migrate_operation_attempts;
use super::super::operation_archive::validate_operation_archive_extent;

#[derive(Debug)]
pub enum ToolHistoryLoadOutcome {
    Missing,
    Loaded(ToolHistoryState),
    /// The checkpoint plus every journal record before the first invalid one.
    RecoveredJournalPrefix {
        state: ToolHistoryState,
        path: std::path::PathBuf,
        error: String,
        /// This load checkpointed the prefix and quarantined the journal, so a
        /// later load does not report it again.
        source_retired: bool,
    },
    Corrupt {
        path: std::path::PathBuf,
        error: String,
        /// This load quarantined the ledger, so a later load does not report it again.
        source_retired: bool,
    },
    UnsupportedVersion {
        path: std::path::PathBuf,
        found: u64,
        supported: u8,
    },
    IoFailure {
        path: std::path::PathBuf,
        error: String,
    },
}

impl ToolHistoryLoadOutcome {
    /// True when the warning reports a change this load made to the thread's
    /// durable ledger state. Unsupported, unreadable or unretired sources are
    /// reported again by every load.
    pub fn warning_is_one_shot(&self) -> bool {
        matches!(
            self,
            Self::RecoveredJournalPrefix { source_retired: true, .. }
                | Self::Corrupt { source_retired: true, .. }
        )
    }

    pub fn into_state_and_warning(self) -> (ToolHistoryState, Option<String>) {
        match self {
            Self::Missing => (ToolHistoryState::default(), None),
            Self::Loaded(state) => (state, None),
            Self::RecoveredJournalPrefix { state, path, error, .. } => (
                state,
                Some(format!(
                    "Recovered completed-tool history up to the first corrupt record of journal {}: {error}",
                    path.display()
                )),
            ),
            Self::Corrupt { path, error, .. } => (
                ToolHistoryState::default(),
                Some(format!(
                    "Ignoring corrupt completed-tool history ledger {}: {error}",
                    path.display()
                )),
            ),
            Self::UnsupportedVersion {
                path,
                found,
                supported,
            } => (
                ToolHistoryState::default(),
                Some(format!(
                    "Completed-tool history ledger {} has unsupported version {found}; this build supports version {supported}. Tool-history writes are disabled while the unsupported file is present",
                    path.display()
                )),
            ),
            Self::IoFailure { path, error } => (
                ToolHistoryState::default(),
                Some(format!(
                    "Could not read completed-tool history ledger {}: {error}",
                    path.display()
                )),
            ),
        }
    }
}

/// Initialization owns validation after history reconstruction, immediately
/// before its durable replacement. Do not hash the same set during loading.
pub async fn load_tool_history_state_for_initialization(
    codex_home: &std::path::Path,
    thread_id: &str,
) -> ToolHistoryLoadOutcome {
    load_tool_history_state(codex_home, thread_id, true).await
}

/// Reads a parent ledger for fork without reconciling the parent's protection markers.
///
/// The parent can still be live while the child is initialized. Mutating its artifact ownership
/// from the child would race with a parent tool result between marker creation and ledger persist.
pub async fn load_tool_history_state_for_fork(
    codex_home: &std::path::Path,
    thread_id: &str,
) -> ToolHistoryLoadOutcome {
    load_tool_history_state(codex_home, thread_id, false).await
}

async fn load_tool_history_state(
    codex_home: &Path,
    thread_id: &str,
    repair: bool,
) -> ToolHistoryLoadOutcome {
    let path = ledger_path(codex_home, thread_id);
    let journal_path = journal_path(codex_home, thread_id);
    // The live-session lease already fences ordinary startup. Independent
    // callers may race after the snapshot lock is released, including while
    // artifact hydration/sync is in flight. Never write back a stale snapshot.
    for _ in 0..3 {
        let (mut outcome, recovery) = match tokio::task::spawn_blocking({
            let path = path.clone();
            let journal_path = journal_path.clone();
            move || {
                let mut recovery = None;
                let outcome = load_tool_history_snapshot(path, journal_path, repair, &mut recovery);
                (outcome, recovery)
            }
        })
        .await
        {
            Ok(snapshot) => snapshot,
            Err(error) => {
                return ToolHistoryLoadOutcome::IoFailure {
                    path,
                    error: error.to_string(),
                };
            }
        };
        match &mut outcome {
            ToolHistoryLoadOutcome::Loaded(state)
            | ToolHistoryLoadOutcome::RecoveredJournalPrefix { state, .. } => {
                hydrate_legacy_artifact_directories(codex_home, thread_id, state).await;
                if repair && state.operation_attempts.iter().any(|(operation, attempts)| {
                    attempts.needs_migration(operation)
                }) {
                    let original = state.clone();
                    let home = codex_home.to_path_buf();
                    let id = thread_id.to_owned();
                    match tokio::task::spawn_blocking(move || migrate_operation_attempts(&home, &id, original)).await {
                        Ok(Ok(migrated)) => *state = migrated,
                        Ok(Err(error)) => tracing::warn!(target: super::LOG_TARGET, %error, "retaining inline legacy operation attempts"),
                        Err(error) => tracing::warn!(target: super::LOG_TARGET, %error, "legacy operation attempt migration interrupted"),
                    }
                }
            }
            _ => {}
        }
        let Some(source) = recovery else {
            return outcome;
        };
        if let ToolHistoryLoadOutcome::RecoveredJournalPrefix { state, .. } = &outcome
            && let Err(error) = validate_operation_archive_extent(codex_home, thread_id, state).await
        {
            return repair_failure(outcome, error);
        }
        if let ToolHistoryRecoverySource::JournalPrefix { .. } = &source
            && let Err(error) =
                codex_tool_artifacts::sync_tool_output_artifacts(codex_home, thread_id).await
        {
            return repair_failure(outcome, format!("failed to sync checkpoint artifacts: {error}"));
        }

        let repaired = tokio::task::spawn_blocking({
            let path = path.clone();
            let journal_path = journal_path.clone();
            move || repair_tool_history_snapshot(&path, &journal_path, outcome, source)
        })
        .await;
        match repaired {
            Ok(Some(outcome)) => return outcome,
            Ok(None) => continue,
            Err(error) => {
                return ToolHistoryLoadOutcome::IoFailure {
                    path,
                    error: error.to_string(),
                };
            }
        }
    }
    ToolHistoryLoadOutcome::IoFailure {
        path,
        error: "completed-tool history changed repeatedly during recovery".to_string(),
    }
}
