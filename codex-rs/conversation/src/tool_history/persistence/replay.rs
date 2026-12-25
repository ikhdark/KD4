//! Read versioned checkpoints, validate journal boundaries and recover guarded prefixes.

use std::collections::BTreeMap;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Seek;
use std::path::Path;

use serde::Deserialize;
use serde::Serialize;
use serde_json::value::RawValue;
use sha2::Digest;
use sha2::Sha256;

use crate::digest_writer::DigestWriter;
use crate::tool_history::ToolHistoryMutation;
use crate::tool_history::ToolHistoryState;

use super::JOURNAL_VERSION;
use super::LEDGER_VERSION;
use super::ToolHistoryJournalChecksumRef;
use super::ToolHistoryLoadOutcome;

fn supported_history_version(version: u64, current: u8) -> bool {
    (1..=u64::from(current)).contains(&version)
}

#[derive(Deserialize, Serialize)]
struct ToolHistoryLedgerFile {
    version: u8,
    #[serde(default)]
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

#[derive(Deserialize)]
struct ToolHistoryJournalMutationRef<'a> {
    #[serde(borrow)]
    mutation: &'a RawValue,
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
    #[serde(default)]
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
    supported: u8,
) -> Result<T, ToolHistoryJournalLoadError> {
    match serde_json::from_slice::<T>(bytes) {
        Ok(value) if supported_history_version(value.history_version(), supported) => Ok(value),
        Ok(value) => Err(ToolHistoryJournalLoadError::UnsupportedVersion(value.history_version())),
        Err(error) => {
            // Future schemas and versions outside u8 still need the explicit
            // unsupported outcome. Only failed typed decodes traverse twice.
            if let Ok(header) = serde_json::from_slice::<ToolHistoryVersionHeader>(bytes)
                && !supported_history_version(header.version, supported)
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
        && !supported_history_version(value.history_version(), LEDGER_VERSION)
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
        // bytes, including the suffix, before any compatibility reread.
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
                Ok(header) if !supported_history_version(header.version, LEDGER_VERSION) => {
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
            decode_tool_history_version::<ToolHistoryJournalRecord>(line, JOURNAL_VERSION)?;
        let checksum = tool_history_journal_checksum(
            record.version,
            record.writer_id.as_str(),
            record.sequence,
            &record.mutation,
        )
        .map_err(ToolHistoryJournalLoadError::Corrupt)?;
        if checksum != record.checksum_sha256
            && !(record.version == 1 && matches_legacy_scope_checksum(line, &record))
        {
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
        on_record(&record.writer_id, record.sequence, &checksum);
    }
    Ok(())
}

fn matches_legacy_scope_checksum(line: &[u8], record: &ToolHistoryJournalRecord) -> bool {
    // Older v1 workspace evidence recorded success but had no scope version.
    // Check what the writer hashed without widening compatibility to records
    // that lack an outcome or to other, unrecognized mutation shapes.
    if !matches!(record.mutation, ToolHistoryMutation::RegisterWorkspaceEvidence { .. }) {
        return false;
    }
    let Ok(original) = serde_json::from_slice::<ToolHistoryJournalMutationRef<'_>>(line) else {
        return false;
    };
    #[derive(Deserialize)]
    struct ObservationFields {
        successful: Option<bool>,
        source_scope_version: Option<u8>,
    }
    #[derive(Deserialize)]
    struct WorkspaceMutation {
        observation: ObservationFields,
    }
    let Ok(legacy) = serde_json::from_str::<WorkspaceMutation>(original.mutation.get()) else {
        return false;
    };
    legacy.observation.successful.is_some()
        && legacy.observation.source_scope_version.is_none()
        && tool_history_journal_checksum(record.version, &record.writer_id, record.sequence, original.mutation)
            .is_ok_and(|checksum| checksum == record.checksum_sha256)
}

fn tool_history_journal_checksum(
    version: u8,
    writer_id: &str,
    sequence: u64,
    mutation: &(impl Serialize + ?Sized),
) -> Result<String, String> {
    let mut hasher = Sha256::new();
    serde_json::to_writer(
        DigestWriter(&mut hasher),
        &ToolHistoryJournalChecksumRef {
            version,
            writer_id,
            sequence,
            mutation,
        },
    )
    .map_err(|error| format!("failed to serialize tool-history journal checksum: {error}"))?;
    Ok(hex::encode(hasher.finalize()))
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
