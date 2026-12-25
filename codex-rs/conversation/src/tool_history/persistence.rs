//! Completed-tool history load/write admission, checkpoint commits and journal durability.

mod legacy_directories;
mod load;
mod quarantine;
mod repair;
mod replay;

use std::collections::BTreeMap;
use std::io::BufWriter;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use serde::Serialize;

use super::ToolHistoryMutation;
use super::ToolHistoryState;
use super::operation_archive::validate_operation_archive_extent;
use super::sha256;
use replay::read_checkpoint_sequences;
use replay::replay_tool_history_journal;
pub use load::ToolHistoryLoadOutcome;
pub use load::load_tool_history_state_for_fork;
pub use load::load_tool_history_state_for_initialization;
use quarantine::corrupt_ledger_quarantine_path;
use quarantine::rename_tool_history_for_quarantine;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

const JOURNAL_VERSION: u8 = 2;
const LEDGER_VERSION: u8 = 2;

#[derive(Serialize)]
struct ToolHistoryLedgerRef<'a> {
    version: u8,
    journal_sequences: &'a BTreeMap<String, u64>,
    state: &'a ToolHistoryState,
}

#[derive(Serialize)]
struct ToolHistoryJournalChecksumRef<'a, M: ?Sized> {
    version: u8,
    writer_id: &'a str,
    sequence: u64,
    mutation: &'a M,
}

#[derive(Clone, Eq, PartialEq)]
struct JournalStamp {
    len: u64,
    modified: std::time::SystemTime,
    created: Option<std::time::SystemTime>,
}

fn journal_stamp(path: &Path) -> std::io::Result<Option<JournalStamp>> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(Some(JournalStamp {
            len: metadata.len(),
            modified: metadata.modified()?,
            created: metadata.created().ok(),
        })),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

struct ValidatedJournalSources {
    ledger: Option<JournalStamp>,
    journal: Option<JournalStamp>,
    sequences: BTreeMap<String, u64>,
}

/// Owned by the persistence worker, under the existing per-thread I/O permit.
#[derive(Default)]
pub struct ToolHistoryJournalWriter {
    file: Option<std::fs::File>,
    // Append admission can validate the sources without owning an open handle
    // or trusting their sequence boundary for checkpoint publication.
    validated_sources: Option<ValidatedJournalSources>,
    // Only successful checkpoint publication establishes a trusted boundary
    // for superseding existing journal mutations with the worker's mirror.
    checkpoint_boundary_trusted: bool,
}

impl ToolHistoryJournalWriter {
    fn invalidate_sources(&mut self) {
        self.file = None;
        self.validated_sources = None;
        self.checkpoint_boundary_trusted = false;
    }

    fn sources_match(
        &self,
        ledger: Option<&Option<JournalStamp>>,
        journal: &Option<JournalStamp>,
    ) -> bool {
        self.validated_sources
            .as_ref()
            .is_some_and(|sources| ledger == Some(&sources.ledger) && journal == &sources.journal)
    }
}

pub async fn persist_tool_history_state(
    codex_home: &std::path::Path,
    thread_id: &str,
    state: &ToolHistoryState,
) -> Result<(), String> {
    persist_tool_history_state_with_writer(
        codex_home,
        thread_id,
        Arc::new(state.clone()),
        Arc::default(),
    )
    .await
}

/// `state` is the caller's immutable snapshot; the blocking writer serializes
/// that exact value rather than taking a second deep copy of it.
pub async fn persist_tool_history_state_with_writer(
    codex_home: &std::path::Path,
    thread_id: &str,
    state: Arc<ToolHistoryState>,
    writer: Arc<std::sync::Mutex<ToolHistoryJournalWriter>>,
) -> Result<(), String> {
    validate_operation_archive_extent(codex_home, thread_id, &state).await?;
    codex_tool_artifacts::sync_tool_output_artifacts(codex_home, thread_id)
        .await
        .map_err(|error| format!("failed to sync checkpoint artifacts: {error}"))?;
    let path = ledger_path(codex_home, thread_id);
    let journal_path = journal_path(codex_home, thread_id);
    tokio::task::spawn_blocking(move || {
        // The transaction lock lives in the ledger directory; report its
        // creation failure as the ledger-directory failure it is.
        if let Some(directory) = path.parent() {
            std::fs::create_dir_all(directory)
                .map_err(|err| format!("failed to create tool-history ledger directory: {err}"))?;
        }
        let _transaction = codex_file_system::acquire_atomic_write_lock(&path)
            .map_err(|error| error.to_string())?;
        if state.is_persisted_empty() && tool_history_storage_is_definitely_absent(&path, &journal_path) {
            return Ok(());
        }
        let mut writer = writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Production callers hold the per-thread I/O permit: this snapshot
        // supersedes every record currently in the journal, including old writers.
        let ledger_stamp = journal_stamp(&path).ok();
        let current_journal_stamp = journal_stamp(&journal_path).ok();
        let trusted_boundary = current_journal_stamp
            .as_ref()
            .is_some_and(|journal| writer.sources_match(ledger_stamp.as_ref(), journal));
        let journal_sequences = if let Some(sources) = writer
            .validated_sources
            .take()
            .filter(|_| trusted_boundary && writer.checkpoint_boundary_trusted)
        {
            sources.sequences
        } else {
            let mut sequences = read_checkpoint_sequences(&path, /*validate_state*/ false)
                .map_err(|error| format!("failed to read checkpoint journal boundary: {error:?}"))?;
            replay_tool_history_journal(&journal_path, &mut sequences, |_, _, _| {})
                .map_err(|error| format!("failed to validate checkpoint journal boundary: {error:?}"))?;
            sequences
        };
        // Close the retained handle before compaction removes it. Partial
        // publication must not leave either cache usable.
        writer.invalidate_sources();
        commit_tool_history_checkpoint(&path, &journal_path, &state, &journal_sequences, false)?;
        writer.validated_sources = Some(ValidatedJournalSources {
            ledger: journal_stamp(&path).map_err(|error| error.to_string())?,
            journal: None,
            sequences: journal_sequences,
        });
        writer.checkpoint_boundary_trusted = true;
        Ok(())
    })
    .await
    .map_err(|err| format!("tool-history ledger writer failed: {err}"))?
}

fn commit_tool_history_checkpoint(
    path: &Path,
    journal_path: &Path,
    state: &ToolHistoryState,
    journal_sequences: &BTreeMap<String, u64>,
    quarantine_corrupt_journal: bool,
) -> Result<(), String> {
    let directory = path
        .parent()
        .ok_or_else(|| "tool-history ledger has no parent directory".to_string())?;
    let mut temp = tempfile::NamedTempFile::new_in(directory)
        .map_err(|err| format!("failed to create tool-history ledger temporary: {err}"))?;
    {
        let mut writer = BufWriter::new(temp.as_file_mut());
        serde_json::to_writer(
            &mut writer,
            &ToolHistoryLedgerRef {
                version: LEDGER_VERSION,
                journal_sequences,
                state,
            },
        )
        .map_err(|err| format!("failed to write tool-history ledger: {err}"))?;
        writer
            .flush()
            .map_err(|err| format!("failed to flush tool-history ledger: {err}"))?;
    }
    temp.as_file_mut()
        .sync_all()
        .map_err(|err| format!("failed to sync tool-history ledger: {err}"))?;
    codex_file_system::persist_synced_file(temp, path, directory)
        .map_err(|err| format!("failed to commit tool-history ledger: {err}"))?;
    // Commit first: a crash before retiring the source replays only records
    // beyond this checkpoint's sequence boundary, never loses its prefix.
    let retire = if quarantine_corrupt_journal {
        rename_tool_history_for_quarantine(journal_path, &corrupt_ledger_quarantine_path(journal_path))
    } else {
        std::fs::remove_file(journal_path)
    };
    match retire {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "failed to clear compacted tool-history journal: {error}"
            ));
        }
    }
    sync_tool_history_ledger_directory(directory)
}

fn tool_history_storage_is_definitely_absent(ledger_path: &Path, journal_path: &Path) -> bool {
    [ledger_path, journal_path]
        .into_iter()
        .all(|path| matches!(path.try_exists(), Ok(false)))
}

struct PreparedJournalRecord {
    sequence: u64,
    offset: usize,
    checksum: String,
}

fn prepare_tool_history_mutations(
    writer_id: &str,
    mutations: &[(u64, ToolHistoryMutation)],
) -> Result<(Vec<u8>, Vec<PreparedJournalRecord>), String> {
    let mut bytes = Vec::new();
    let mut records = Vec::<PreparedJournalRecord>::with_capacity(mutations.len());
    for (sequence, mutation) in mutations {
        if *sequence == 0
            || records
                .last()
                .is_some_and(|last| last.sequence.checked_add(1) != Some(*sequence))
        {
            return Err(format!("non-contiguous tool-history append sequence {sequence}"));
        }
        let offset = bytes.len();
        serde_json::to_writer(
            &mut bytes,
            &ToolHistoryJournalChecksumRef {
                version: JOURNAL_VERSION,
                writer_id,
                sequence: *sequence,
                mutation,
            },
        )
        .map_err(|error| format!("failed to serialize tool-history journal: {error}"))?;
        // The checksum envelope is the record without its final checksum
        // field. Hash it before replacing the closing brace, keeping the exact
        // envelope bytes without serializing the potentially large mutation twice.
        let checksum = sha256(&bytes[offset..]);
        bytes.truncate(bytes.len() - 1);
        bytes.extend_from_slice(b",\"checksum_sha256\":\"");
        bytes.extend_from_slice(checksum.as_bytes());
        bytes.extend_from_slice(b"\"}\n");
        records.push(PreparedJournalRecord { sequence: *sequence, offset, checksum });
    }
    Ok((bytes, records))
}

/// Append a contiguous sequence batch. A matching retry of records still in
/// the validated journal is idempotent; compacted sequence numbers cannot be
/// reused. After replacing a failed batch with a full checkpoint, callers
/// must start a fresh writer identity before issuing different mutations.
pub async fn persist_tool_history_mutations_with_writer(
    codex_home: &std::path::Path,
    thread_id: &str,
    writer_id: &str,
    mutations: &[(u64, ToolHistoryMutation)],
    writer: Arc<std::sync::Mutex<ToolHistoryJournalWriter>>,
) -> Result<u64, String> {
    if mutations.is_empty() {
        return Ok(0);
    }
    let path = journal_path(codex_home, thread_id);
    let ledger = ledger_path(codex_home, thread_id);
    let writer_id = writer_id.to_owned();
    let mutations = mutations.to_vec();
    tokio::task::spawn_blocking(move || {
        let (bytes, records) = prepare_tool_history_mutations(&writer_id, &mutations)?;
        drop(mutations);
        let _transaction = codex_file_system::acquire_atomic_write_lock(&ledger)
            .map_err(|error| error.to_string())?;
        let mut writer = writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current_stamp = journal_stamp(&path).map_err(|error| error.to_string())?;
        let ledger_stamp = journal_stamp(&ledger).ok();
        if !writer.sources_match(ledger_stamp.as_ref(), &current_stamp) {
            writer.invalidate_sources();
        }
        // If the caller did not observe an earlier append, only the new suffix
        // is writable. Verify the overlapping payloads from the journal itself;
        // a checkpoint boundary alone cannot authenticate a reused sequence.
        let matching = |sources: &ValidatedJournalSources| {
            sources
                .sequences
                .get(writer_id.as_str())
                .is_none_or(|sequence| records[0].sequence > *sequence)
        };
        let checkpoint_already_validated = writer.validated_sources.is_some();
        let mut matched_records = 0;
        let mut sequences = if let Some(sources) = writer.validated_sources.take().filter(matching) {
            sources.sequences
        } else {
            let mut sequences = read_checkpoint_sequences(&ledger, !checkpoint_already_validated)
                .map_err(|error| format!("tool-history writes disabled: {error:?}"))?;
            replay_tool_history_journal(&path, &mut sequences, |source, sequence, checksum| {
                if source == writer_id.as_str()
                    && records.get(matched_records).is_some_and(|record| {
                        record.sequence == sequence && record.checksum.as_str() == checksum
                    })
                {
                    matched_records += 1;
                }
            })
            .map_err(|error| format!("tool-history writes disabled: {error:?}"))?;
            sequences
        };
        let Some(first_new) = records.get(matched_records) else {
            // There was no append, so preserve the preceding durability and
            // leave any torn suffix for the next append/checkpoint.
            return Ok(0);
        };
        let boundary = sequences.get(writer_id.as_str()).copied().unwrap_or_default();
        if boundary.checked_add(1) != Some(first_new.sequence) {
            return Err(format!(
                "tool-history append starts at sequence {} after boundary {boundary}; overlapping records must match the retained journal",
                first_new.sequence
            ));
        }
        let bytes = &bytes[first_new.offset..];
        let persisted_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let directory = path
            .parent()
            .ok_or_else(|| "tool-history journal has no parent directory".to_string())?;
        std::fs::create_dir_all(directory)
            .map_err(|error| format!("failed to create tool-history journal directory: {error}"))?;
        let retained = writer.file.is_some();
        let mut file = match writer.file.take() {
            Some(file) => file,
            None => std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .truncate(false)
                .open(&path)
                .map_err(|error| format!("failed to open tool-history journal: {error}"))?,
        };
        let existing_len = current_stamp.as_ref().map_or(0, |stamp| stamp.len);
        if existing_len > 0 && !retained {
            // A complete journal needs only its final byte inspected. Scan an
            // incomplete tail backwards with fixed memory instead of rereading
            // the full journal into a growing allocation on every append.
            let mut chunk = [0_u8; 8 * 1024];
            let mut remaining = existing_len;
            let mut scan_bytes = 1;
            let complete_len = loop {
                if remaining == 0 {
                    break 0;
                }
                let chunk_start = remaining.saturating_sub(scan_bytes);
                let chunk_len = (remaining - chunk_start) as usize;
                file.seek(SeekFrom::Start(chunk_start))
                    .map_err(|error| format!("failed to seek tool-history journal: {error}"))?;
                file.read_exact(&mut chunk[..chunk_len])
                    .map_err(|error| format!("failed to read tool-history journal: {error}"))?;
                if let Some(index) = chunk[..chunk_len].iter().rposition(|byte| *byte == b'\n') {
                    break chunk_start + index as u64 + 1;
                }
                remaining = chunk_start;
                scan_bytes = chunk.len() as u64;
            };
            if complete_len < existing_len {
                // An append-only Windows handle cannot truncate. Keep append
                // semantics for records and use a writable handle for repair.
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .and_then(|repair| repair.set_len(complete_len))
                    .map_err(|error| {
                        format!("failed to repair incomplete tool-history journal: {error}")
                    })?;
            }
        }
        let append_offset = file
            .seek(SeekFrom::End(0))
            .map_err(|error| format!("failed to seek tool-history journal append: {error}"))?;
        if retained && append_offset != existing_len {
            writer.invalidate_sources();
            return Err("tool-history journal changed before append".to_string());
        }
        file.write_all(bytes).map_err(|error| {
            writer.invalidate_sources();
            format!("failed to append tool-history journal: {error}")
        })?;
        // write_all under the transaction lock is the append acknowledgement.
        // If the post-write metadata cannot validate the cache, discard only
        // the cache rather than reporting a retryable error for accepted bytes.
        let appended_stamp = journal_stamp(&path).ok().flatten();
        if let Some(ledger) = ledger_stamp
            && appended_stamp
                .as_ref()
                .is_some_and(|stamp| stamp.len == append_offset.saturating_add(persisted_bytes))
        {
            sequences.insert(writer_id, records.last().unwrap_or_else(|| unreachable!("nonempty batch")).sequence);
            writer.validated_sources = Some(ValidatedJournalSources {
                ledger,
                journal: appended_stamp,
                sequences,
            });
            writer.file = Some(file);
        } else {
            writer.invalidate_sources();
        }
        // Appends must be visible to readers, but crash durability belongs to
        // the ordered terminal checkpoint, alongside the rollout flush.
        Ok(persisted_bytes)
    })
    .await
    .map_err(|error| format!("tool-history journal writer failed: {error}"))?
}

fn ledger_path(codex_home: &std::path::Path, thread_id: &str) -> std::path::PathBuf {
    codex_home
        .join("tool-history")
        .join(format!("{thread_id}.json"))
}

fn journal_path(codex_home: &std::path::Path, thread_id: &str) -> std::path::PathBuf {
    codex_home
        .join("tool-history")
        .join(format!("{thread_id}.journal.jsonl"))
}

fn sync_tool_history_ledger_directory(directory: &std::path::Path) -> Result<(), String> {
    sync_tool_history_ledger_directory_impl(directory)
}

fn sync_tool_history_ledger_directory_impl(directory: &std::path::Path) -> Result<(), String> {
    #[cfg(unix)]
    std::fs::File::open(directory)
        .and_then(|file| file.sync_all())
        .map_err(|error| format!("failed to sync tool-history directory: {error}"))?;
    #[cfg(not(unix))]
    let _ = directory; // Windows checkpoint publication and quarantine use write-through.
    Ok(())
}
