//! Owns the guarded repair of a corrupt ledger source.

use std::path::Path;

use crate::tool_history::persistence::ToolHistoryLoadOutcome;
use crate::tool_history::persistence::commit_tool_history_checkpoint;
use crate::tool_history::persistence::corrupt_ledger_quarantine_path;
use crate::tool_history::persistence::rename_tool_history_for_quarantine;
use crate::tool_history::persistence::replay::ToolHistoryRecoverySource;
use crate::tool_history::persistence::replay::read_tool_history_source_digest;
use crate::tool_history::persistence::sync_tool_history_ledger_directory;
use super::NO_PARENT_DIRECTORY;

pub(in crate::tool_history::persistence) fn repair_tool_history_snapshot(
    ledger_path: &Path,
    journal_path: &Path,
    mut outcome: ToolHistoryLoadOutcome,
    source: ToolHistoryRecoverySource,
) -> Option<ToolHistoryLoadOutcome> {
    let _transaction = match codex_file_system::acquire_atomic_write_lock(ledger_path) {
        Ok(lock) => lock,
        Err(error) => return Some(repair_failure(outcome, error.to_string())),
    };
    let result = match (&mut outcome, source) {
        (
            ToolHistoryLoadOutcome::Corrupt { path, error, source_retired },
            ToolHistoryRecoverySource::CorruptLedger(ledger),
        ) => {
            match read_tool_history_source_digest(ledger_path) {
                Ok(current) if current == Some(ledger) => {
                    let quarantine_path = corrupt_ledger_quarantine_path(path);
                    rename_tool_history_for_quarantine(path, &quarantine_path)
                        .map_err(|error| error.to_string())
                        .and_then(|()| {
                            let original = std::mem::replace(path, quarantine_path);
                            let directory = path.parent().ok_or_else(|| {
                                NO_PARENT_DIRECTORY.to_string()
                            })?;
                            sync_tool_history_ledger_directory(directory)?;
                            *error = format!(
                                "{error}; quarantined from {} to {}",
                                original.display(),
                                path.display()
                            );
                            *source_retired = true;
                            Ok(())
                        })
                }
                Ok(_) => return None,
                Err(error) => Err(error.to_string()),
            }
        }
        (
            ToolHistoryLoadOutcome::RecoveredJournalPrefix { state, error, source_retired, .. },
            ToolHistoryRecoverySource::JournalPrefix { ledger, journal, sequences },
        ) => {
            let current = read_tool_history_source_digest(ledger_path)
                .and_then(|current_ledger| {
                    if current_ledger != ledger {
                        return Ok(false);
                    }
                    read_tool_history_source_digest(journal_path)
                        .map(|current| current == Some(journal))
                });
            match current {
                Ok(false) => return None,
                Ok(true) => commit_tool_history_checkpoint(ledger_path, journal_path, state, &sequences, true)
                    .map(|()| {
                        *error = format!("{error}; recovered prefix checkpointed and journal quarantined");
                        *source_retired = true;
                    }),
                Err(error) => Err(error.to_string()),
            }
        }
        _ => unreachable!("recovery sources belong to the corresponding load outcome"),
    };
    Some(match result {
        Ok(()) => outcome,
        Err(error) => repair_failure(outcome, error),
    })
}

pub(in crate::tool_history::persistence) fn repair_failure(mut outcome: ToolHistoryLoadOutcome, failure: String) -> ToolHistoryLoadOutcome {
    match &mut outcome {
        ToolHistoryLoadOutcome::RecoveredJournalPrefix { error, .. } => {
            *error = format!("{error}; failed to checkpoint recovered prefix: {failure}");
        }
        ToolHistoryLoadOutcome::Corrupt { error, .. } => {
            *error = format!("{error}; failed to quarantine ledger: {failure}");
        }
        _ => {}
    }
    outcome
}
