//! Read versioned checkpoints, validate journal boundaries and recover guarded prefixes.

use std::collections::BTreeMap;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Seek;
use std::path::Path;

use serde::Deserialize;
use sha2::Digest;
use sha2::Sha256;

use crate::tool_history::ToolHistoryMutation;
use crate::tool_history::ToolHistoryState;

use super::JOURNAL_VERSION;
use super::LEDGER_VERSION;
use super::ToolHistoryLoadOutcome;

#[derive(Deserialize)]
struct ToolHistoryLedgerFile {
    version: u8,
    journal_sequences: BTreeMap<String, u64>,
    state: ToolHistoryState,
}

#[derive(Deserialize)]
struct ToolHistoryJournalRecord {
    version: u8,
    writer_id: String,
    sequence: u64,
    mutation: ToolHistoryMutation,
    checksum_sha256: String,
}

#[derive(Debug)]
pub(super) enum ToolHistoryJournalLoadError {
    Corrupt(String),
    UnsupportedVersion(u64),
    Io(String),
}

trait ToolHistoryVersion {
    fn history_version(&self) -> u64;
}

impl ToolHistoryVersion for ToolHistoryLedgerFile {
    fn history_version(&self) -> u64 { u64::from(self.version) }
}

impl ToolHistoryVersion for ToolHistoryJournalRecord {
    fn history_version(&self) -> u64 { u64::from(self.version) }
}

#[derive(Deserialize)]
struct CheckpointSequences {
    version: u64,
    journal_sequences: BTreeMap<String, u64>,
}

impl ToolHistoryVersion for CheckpointSequences {
    fn history_version(&self) -> u64 { self.version }
}

#[derive(Deserialize)]
struct ToolHistoryVersionHeader {
    version: u64,
}

impl ToolHistoryVersion for ToolHistoryVersionHeader {
    fn history_version(&self) -> u64 { self.version }
}

fn decode_tool_history_version<T: serde::de::DeserializeOwned + ToolHistoryVersion>(
    bytes: &[u8],
) -> Result<T, ToolHistoryJournalLoadError> {
    match serde_json::from_slice::<T>(bytes) {
        Ok(value) if value.history_version() == u64::from(JOURNAL_VERSION) => Ok(value),
        Ok(value) => Err(ToolHistoryJournalLoadError::UnsupportedVersion(value.history_version())),
        Err(error) => {
            // Future schemas and versions outside u8 still need the explicit
            // unsupported outcome. Only failed typed decodes traverse twice.
            if let Ok(header) = serde_json::from_slice::<ToolHistoryVersionHeader>(bytes)
                && header.version != u64::from(JOURNAL_VERSION)
            {
                return Err(ToolHistoryJournalLoadError::UnsupportedVersion(header.version));
            }
            Err(ToolHistoryJournalLoadError::Corrupt(error.to_string()))
        }
    }
}

type ToolHistorySourceDigest = [u8; 32];

pub(super) enum ToolHistoryRecoverySource {
    CorruptLedger(ToolHistorySourceDigest),
    JournalPrefix {
        ledger: Option<ToolHistorySourceDigest>,
        journal: ToolHistorySourceDigest,
        sequences: BTreeMap<String, u64>,
    },
}

pub(super) fn load_tool_history_snapshot(
    path: std::path::PathBuf,
    journal_path: std::path::PathBuf,
    repair: bool,
    recovery: &mut Option<ToolHistoryRecoverySource>,
) -> ToolHistoryLoadOutcome {
    let transaction = match codex_file_system::acquire_atomic_write_lock(&path) {
        Ok(owner) => owner,
        Err(error) => {
            return ToolHistoryLoadOutcome::IoFailure {
                path,
                error: error.to_string(),
            };
        }
    };
    // Ledger replacement, journal append and torn-tail truncation use this
    // lock. Keep it through streaming replay rather than replay a mutable file
    // after unlocking. Derived-state refresh and artifact I/O do not need it.
    let mut ledger_digest = None;
    let checkpoint = match read_tool_history_checkpoint::<ToolHistoryLedgerFile>(
        &path,
        repair.then_some(&mut ledger_digest),
    ) {
        Ok(checkpoint) => checkpoint,
        Err(ToolHistoryJournalLoadError::UnsupportedVersion(found)) => {
            return ToolHistoryLoadOutcome::UnsupportedVersion {
                path,
                found,
                supported: LEDGER_VERSION,
            };
        }
        Err(ToolHistoryJournalLoadError::Io(error)) => {
            return ToolHistoryLoadOutcome::IoFailure { path, error };
        }
        Err(error @ ToolHistoryJournalLoadError::Corrupt(_)) => {
            *recovery = ledger_digest.map(ToolHistoryRecoverySource::CorruptLedger);
            return ToolHistoryLoadOutcome::Corrupt {
                path,
                error: format!("{error:?}"),
                source_retired: false,
            };
        }
    };
    let checkpoint_exists = checkpoint.is_some();
    let (mut state, mut journal_sequences) = match checkpoint {
        Some(mut file) => {
            // Ordered recovery mutations need origins, not expensive
            // receipt derivation. Derive final candidates after replay.
            file.state.rebuild_artifact_index();
            (file.state, file.journal_sequences)
        }
        None => (ToolHistoryState::default(), BTreeMap::new()),
    };
    let journal = match open_tool_history_source(&journal_path, repair) {
        Ok(journal) => journal,
        Err(error) => {
            return ToolHistoryLoadOutcome::IoFailure {
                path: journal_path,
                error: error.to_string(),
            };
        }
    };
    if let Some(mut journal) = journal {
        match replay_tool_history_journal_records(
            &journal_path,
            &mut journal,
            &mut state,
            &mut journal_sequences,
            true,
            |_, _, _| {},
        ) {
            Ok(()) => {}
            Err(ToolHistoryJournalLoadError::Corrupt(error)) => {
                // Include the invalid record and the entire remaining suffix
                // in the guard, not just the records applied to the prefix.
                let journal_digest = match finish_tool_history_source(&mut journal) {
                    Ok(digest) => digest,
                    Err(error) => {
                        return ToolHistoryLoadOutcome::IoFailure {
                            path: journal_path,
                            error: error.to_string(),
                        };
                    }
                };
                drop(transaction);
                state.refresh_derived_and_indexes();
                *recovery = journal_digest.map(|journal| ToolHistoryRecoverySource::JournalPrefix {
                    ledger: ledger_digest,
                    journal,
                    sequences: journal_sequences,
                });
                return ToolHistoryLoadOutcome::RecoveredJournalPrefix {
                    state,
                    path: journal_path,
                    error,
                    source_retired: false,
                };
            }
            Err(ToolHistoryJournalLoadError::UnsupportedVersion(found)) => {
                return ToolHistoryLoadOutcome::UnsupportedVersion {
                    path: journal_path,
                    found,
                    supported: JOURNAL_VERSION,
                };
            }
            Err(ToolHistoryJournalLoadError::Io(error)) => {
                return ToolHistoryLoadOutcome::IoFailure {
                    path: journal_path,
                    error,
                };
            }
        }
    } else if !checkpoint_exists {
        return ToolHistoryLoadOutcome::Missing;
    }
    drop(transaction);
    state.refresh_derived_and_indexes();
    ToolHistoryLoadOutcome::Loaded(state)
}

struct ToolHistorySourceReader {
    file: std::fs::File,
    hasher: Option<Sha256>,
}

impl Read for ToolHistorySourceReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.file.read(buffer)?;
        if let Some(hasher) = &mut self.hasher {
            hasher.update(&buffer[..count]);
        }
        Ok(count)
    }
}

fn open_tool_history_source(
    path: &Path,
    hash: bool,
) -> std::io::Result<Option<BufReader<ToolHistorySourceReader>>> {
    match std::fs::File::open(path) {
        Ok(file) => Ok(Some(BufReader::new(ToolHistorySourceReader {
            file,
            hasher: hash.then(Sha256::new),
        }))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn finish_tool_history_source(
    reader: &mut BufReader<ToolHistorySourceReader>,
) -> std::io::Result<Option<ToolHistorySourceDigest>> {
    std::io::copy(reader, &mut std::io::sink())?;
    Ok(reader
        .get_mut()
        .hasher
        .take()
        .map(|hasher| hasher.finalize().into()))
}

pub(super) fn read_tool_history_source_digest(
    path: &Path,
) -> std::io::Result<Option<ToolHistorySourceDigest>> {
    match open_tool_history_source(path, true)? {
        Some(mut reader) => finish_tool_history_source(&mut reader),
        None => Ok(None),
    }
}

fn read_tool_history_checkpoint<T: serde::de::DeserializeOwned + ToolHistoryVersion>(
    path: &Path,
    recovery_digest: Option<&mut Option<ToolHistorySourceDigest>>,
) -> Result<Option<T>, ToolHistoryJournalLoadError> {
    let io_error = |error: std::io::Error| ToolHistoryJournalLoadError::Io(error.to_string());
    let Some(mut reader) =
        open_tool_history_source(path, recovery_digest.is_some()).map_err(io_error)?
    else {
        return Ok(None);
    };

    let decoded = serde_json::from_reader::<_, T>(&mut reader);
    if let Ok(value) = &decoded
        && value.history_version() != u64::from(LEDGER_VERSION)
    {
        return Err(ToolHistoryJournalLoadError::UnsupportedVersion(
            value.history_version(),
        ));
    }

    if let Err(error) = &decoded
        && error.is_io()
    {
        return Err(ToolHistoryJournalLoadError::Io(error.to_string()));
    }
    if let Some(digest) = recovery_digest {
        // A failed decode may have read only a prefix. Hash all original
        // bytes, including the suffix, before the version header is read again.
        *digest = finish_tool_history_source(&mut reader).map_err(io_error)?;
    }

    match decoded {
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            // Preserve explicit unsupported outcomes for a future schema the
            // current type cannot decode. Rewind the same open file; no raw
            // checkpoint-sized buffer is needed for this fallback.
            let mut file = reader.into_inner().file;
            file.rewind().map_err(io_error)?;
            match serde_json::from_reader::<_, ToolHistoryVersionHeader>(BufReader::new(file)) {
                Ok(header) if header.version != u64::from(LEDGER_VERSION) => {
                    Err(ToolHistoryJournalLoadError::UnsupportedVersion(header.version))
                }
                Err(error) if error.is_io() => {
                    Err(ToolHistoryJournalLoadError::Io(error.to_string()))
                }
                _ => Err(ToolHistoryJournalLoadError::Corrupt(error.to_string())),
            }
        }
    }
}

pub(super) fn replay_tool_history_journal(
    path: &Path,
    checkpoint_sequences: &mut BTreeMap<String, u64>,
    on_record: impl FnMut(&str, u64, &str),
) -> Result<(), ToolHistoryJournalLoadError> {
    let reader = open_tool_history_source(path, false)
        .map_err(|error| ToolHistoryJournalLoadError::Io(error.to_string()))?;
    if let Some(mut reader) = reader {
        replay_tool_history_journal_records(
            path,
            &mut reader,
            &mut ToolHistoryState::default(),
            checkpoint_sequences,
            false,
            on_record,
        )?;
    }
    Ok(())
}

fn replay_tool_history_journal_records(
    path: &Path,
    reader: &mut impl BufRead,
    state: &mut ToolHistoryState,
    checkpoint_sequences: &mut BTreeMap<String, u64>,
    apply: bool,
    mut on_record: impl FnMut(&str, u64, &str),
) -> Result<(), ToolHistoryJournalLoadError> {
    let mut line = Vec::new();
    let mut writer_sequences = BTreeMap::<String, u64>::new();
    loop {
        line.clear();
        if reader
            .read_until(b'\n', &mut line)
            .map_err(|error| ToolHistoryJournalLoadError::Io(error.to_string()))?
            == 0
        {
            break;
        }
        let Some(line) = line.strip_suffix(b"\n") else {
            tracing::warn!(target: "codex_core::tool_history",
                path = %path.display(),
                trailing_bytes = line.len(),
                "ignoring incomplete trailing completed-tool history journal record"
            );
            break;
        };
        if line.is_empty() {
            continue;
        }
        let record =
            decode_tool_history_version::<ToolHistoryJournalRecord>(line)?;
        let checksum = journal_record_checksum(line, &record.checksum_sha256);
        if checksum.as_ref() != Some(&record.checksum_sha256) {
            return Err(ToolHistoryJournalLoadError::Corrupt(format!(
                "journal checksum mismatch for writer {} sequence {}",
                record.writer_id, record.sequence
            )));
        }
        if let Some(previous) = writer_sequences.insert(record.writer_id.clone(), record.sequence)
            && previous.checked_add(1) != Some(record.sequence)
        {
            return Err(ToolHistoryJournalLoadError::Corrupt(format!(
                "non-contiguous journal sequence for writer {}: {previous} then {}",
                record.writer_id, record.sequence
            )));
        }
        let checkpoint = checkpoint_sequences.entry(record.writer_id.clone()).or_default();
        if record.sequence > *checkpoint {
            if record.sequence != checkpoint.saturating_add(1) {
                return Err(ToolHistoryJournalLoadError::Corrupt(format!(
                    "journal gap after checkpoint {}: first uncheckpointed sequence {}",
                    *checkpoint, record.sequence
                )));
            }
            if apply {
                if let ToolHistoryMutation::RegisterCandidate { candidate } = &record.mutation {
                    state.register_candidate((**candidate).clone(), false);
                } else {
                    record.mutation.apply(state);
                }
            }
            *checkpoint = record.sequence;
        }
        on_record(&record.writer_id, record.sequence, &record.checksum_sha256);
    }
    Ok(())
}

/// The checksum of the stored bytes without their final checksum field, or
/// `None` when the record does not end with that field.
fn journal_record_checksum(line: &[u8], stored: &str) -> Option<String> {
    let envelope = line.strip_suffix(super::journal_checksum_field(stored).as_bytes())?;
    let mut hasher = Sha256::new();
    hasher.update(envelope);
    hasher.update(b"}");
    Some(hex::encode(hasher.finalize()))
}

// Full replacement must be able to repair a supported checkpoint with a
// readable journal boundary even if its old state is corrupt. Append may use
// this reduced schema only when its cache already validated the full state.
pub(super) fn read_checkpoint_sequences(
    path: &Path,
    validate_state: bool,
) -> Result<BTreeMap<String, u64>, ToolHistoryJournalLoadError> {
    let sequences = if validate_state {
        read_tool_history_checkpoint::<ToolHistoryLedgerFile>(path, None)?
            .map(|checkpoint| checkpoint.journal_sequences)
    } else {
        read_tool_history_checkpoint::<CheckpointSequences>(path, None)?
            .map(|checkpoint| checkpoint.journal_sequences)
    };
    Ok(sequences.unwrap_or_default())
}
