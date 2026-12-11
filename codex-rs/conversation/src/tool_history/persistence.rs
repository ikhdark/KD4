//! Completed-tool history disk compatibility, replay, load/write admission and durability.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io::BufRead;
use std::io::BufReader;
use std::io::BufWriter;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde::Serialize;
use serde_json::value::RawValue;
use sha2::Digest;
use sha2::Sha256;

use crate::digest_writer::DigestWriter;
use crate::operation_history::{ArchivedOperationAttempt, OperationAttempt};

use super::ArtifactOrigin;
use super::ToolHistoryMutation;
use super::ToolHistoryState;
use super::sha256;

const JOURNAL_VERSION: u8 = 2;
const LEDGER_VERSION: u8 = 2;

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

#[derive(Serialize)]
struct ToolHistoryLedgerRef<'a> {
    version: u8,
    journal_sequences: &'a BTreeMap<String, u64>,
    state: &'a ToolHistoryState,
}

#[derive(Deserialize)]
struct ToolHistoryJournalRecord {
    version: u8,
    writer_id: String,
    sequence: u64,
    mutation: ToolHistoryMutation,
    checksum_sha256: String,
}

#[derive(Serialize)]
struct ToolHistoryJournalChecksumRef<'a, M: ?Sized> {
    version: u8,
    writer_id: &'a str,
    sequence: u64,
    mutation: &'a M,
}

#[derive(Deserialize)]
struct ToolHistoryJournalMutationRef<'a> {
    #[serde(borrow)]
    mutation: &'a RawValue,
}

#[derive(Debug)]
enum ToolHistoryJournalLoadError {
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

type ToolHistorySourceDigest = [u8; 32];

enum ToolHistoryRecoverySource {
    CorruptLedger(ToolHistorySourceDigest),
    JournalPrefix {
        ledger: Option<ToolHistorySourceDigest>,
        journal: ToolHistorySourceDigest,
        sequences: BTreeMap<String, u64>,
    },
}

/// Initialization owns validation after history reconstruction, immediately
/// before its durable replacement. Do not hash the same set during loading.
pub async fn load_tool_history_state_for_initialization(
    codex_home: &std::path::Path,
    thread_id: &str,
) -> ToolHistoryLoadOutcome {
    load_tool_history_state(codex_home, thread_id, true).await
}

fn corrupt_ledger_quarantine_path(path: &std::path::Path) -> std::path::PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    path.with_extension(format!("corrupt-{}-{nonce}", std::process::id()))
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
                        Ok(Err(error)) => tracing::warn!(%error, "retaining inline legacy operation attempts"),
                        Err(error) => tracing::warn!(%error, "legacy operation attempt migration interrupted"),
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

fn repair_tool_history_snapshot(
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
                                "tool-history ledger has no parent directory".to_string()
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

fn repair_failure(mut outcome: ToolHistoryLoadOutcome, failure: String) -> ToolHistoryLoadOutcome {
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

fn load_tool_history_snapshot(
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

fn read_tool_history_source_digest(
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

async fn hydrate_legacy_artifact_directories(
    home: &Path,
    thread: &str,
    state: &mut ToolHistoryState,
) {
    let directories = state
        .internal_artifact_origins
        .iter()
        .filter(|(id, ArtifactOrigin(source, _, _, _))| {
            source == "context:artifact_directory"
                && !state.artifact_directory_members.contains_key(*id)
        })
        .map(|(id, ArtifactOrigin(_, bytes, sha, _))| (id.clone(), *bytes, sha.clone()))
        .collect::<Vec<_>>();
    // Tiny directories are cheaper to parse inline. Limit the number of
    // large owned snapshots in flight across concurrent loads as well as
    // processing only one directory at a time within each load.
    const BLOCKING_HYDRATION_MIN_BYTES: u64 = 64 * 1024;
    static LARGE_LEGACY_HYDRATIONS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

    for (id, expected_bytes, expected_sha) in directories {
        let permit = if expected_bytes >= BLOCKING_HYDRATION_MIN_BYTES {
            let Ok(permit) = LARGE_LEGACY_HYDRATIONS.acquire().await else {
                return;
            };
            Some(permit)
        } else {
            None
        };
        let Ok(bytes) = codex_tool_artifacts::read_complete_canonical_snapshot(
            home,
            thread,
            &id,
            usize::try_from(expected_bytes).unwrap_or(0),
        )
        .await
        else {
            continue;
        };
        let members = if let Some(permit) = permit {
            tokio::task::spawn_blocking(move || {
                // Keep the permit with the work if the loading task is dropped.
                let _permit = permit;
                legacy_artifact_directory_members(&bytes, expected_bytes, &expected_sha)
            })
            .await
            .ok()
            .flatten()
        } else {
            legacy_artifact_directory_members(&bytes, expected_bytes, &expected_sha)
        };
        if let Some(members) = members {
            state.artifact_directory_members.insert(id, members);
        }
    }
}

fn legacy_artifact_directory_members(
    bytes: &[u8],
    expected_bytes: u64,
    expected_sha: &str,
) -> Option<BTreeSet<String>> {
    if bytes.len() as u64 != expected_bytes || sha256(bytes) != expected_sha {
        return None;
    }

    // Read only the member IDs. Borrow the directory and pin values so large
    // nested metadata isn't materialized as a second owned JSON tree. Map
    // decoding retains the prior last-field-wins and per-pin skip behavior.
    let directory = serde_json::from_slice::<BTreeMap<String, &RawValue>>(bytes).ok()?;
    let items = serde_json::from_str::<Vec<&RawValue>>(directory.get("items")?.get()).ok()?;
    Some(
        items
            .into_iter()
            .filter_map(|pin| {
                let fields =
                    serde_json::from_str::<BTreeMap<String, &RawValue>>(pin.get()).ok()?;
                serde_json::from_str::<String>(fields.get("artifact_id")?.get()).ok()
            })
            .collect(),
    )
}

fn replay_tool_history_journal(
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

// Full replacement must be able to repair a supported checkpoint with a
// readable journal boundary even if its old state is corrupt. Append may use
// this reduced schema only when its cache already validated the full state.
fn read_checkpoint_sequences(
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
            sequences.insert(writer_id, records.last().expect("nonempty batch").sequence);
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

fn operation_archive_path(codex_home: &Path, thread_id: &str) -> Result<std::path::PathBuf, String> {
    let id = codex_protocol::ThreadId::try_from(thread_id)
        .map_err(|_| "invalid operation archive thread id")?;
    Ok(codex_home.join("tool-history").join(format!("{id}.attempts")))
}

fn open_operation_archive_for_append(path: &Path, read: bool) -> Result<Option<std::fs::File>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return Err("indirect operation archive".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(read).append(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT: never follow a replaced leaf.
        options.custom_flags(0x0020_0000);
    }
    let file = options.open(path).map_err(|error| error.to_string())?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if file.metadata().map_err(|error| error.to_string())?.file_attributes()
            & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err("indirect operation archive".into());
        }
    }
    Ok(Some(file))
}

fn publish_operation_archive_file(
    staged: tempfile::NamedTempFile,
    path: &Path,
    directory: &Path,
) -> Result<(), String> {
    staged.as_file().sync_all().map_err(|error| error.to_string())?;
    codex_file_system::persist_synced_file(staged, path, directory)
        .map_err(|error| error.to_string())
}

/// Original records are private ranges in the per-thread archive. Write and
/// sync the exact bytes before returning a locator eligible for the journal.
fn archive_operation_attempt_blocking(
    path: &Path,
    attempt: &OperationAttempt,
) -> Result<Option<ArchivedOperationAttempt>, String> {
    if attempt.archived_original().is_some() {
        return Ok(None);
    }
    let bytes = serde_json::to_vec(attempt).map_err(|error| error.to_string())?;
    let directory = path.parent().ok_or("operation archive has no parent directory")?;
    std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let _transaction = codex_file_system::acquire_atomic_write_lock(path).map_err(|error| error.to_string())?;
    let offset = if let Some(mut file) = open_operation_archive_for_append(path, /*read*/ false)? {
        let offset = file.metadata().map_err(|error| error.to_string())?.len();
        file.write_all(&bytes).and_then(|()| file.sync_all()).map_err(|error| error.to_string())?;
        offset
    } else {
        let mut staged = tempfile::NamedTempFile::new_in(directory).map_err(|error| error.to_string())?;
        staged.as_file_mut().write_all(&bytes).map_err(|error| error.to_string())?;
        publish_operation_archive_file(staged, path, directory)?;
        0
    };
    Ok(Some(ArchivedOperationAttempt {
        offset,
        bytes: bytes.len() as u64,
        sha256: sha256(&bytes),
    }))
}

pub async fn archive_operation_attempt(
    codex_home: &Path,
    thread_id: &str,
    attempt: OperationAttempt,
    session_owner: Option<Arc<dyn Send + Sync>>,
) -> OperationAttempt {
    if !attempt.needs_archive() || session_owner.is_none() {
        return attempt;
    }
    let path = match operation_archive_path(codex_home, thread_id) {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(%error, "retaining inline operation attempt");
            return attempt;
        }
    };
    let attempt = Arc::new(attempt);
    let writing = Arc::clone(&attempt);
    let result = tokio::task::spawn_blocking(move || {
        let _session_owner = session_owner;
        archive_operation_attempt_blocking(&path, &writing)
    }).await;
    let mut attempt = Arc::unwrap_or_clone(attempt);
    // Disk or worker failure must not erase uncertain owner recovery.
    match result {
        Ok(Ok(Some(original))) => attempt.archive(original),
        Ok(Ok(None)) => {}
        Ok(Err(error)) => tracing::warn!(%error, "retaining inline operation attempt"),
        Err(error) => tracing::warn!(%error, "operation archive worker interrupted; retaining inline attempt"),
    }
    attempt
}

fn migrate_operation_attempts(
    codex_home: &Path,
    thread_id: &str,
    state: ToolHistoryState,
) -> Result<ToolHistoryState, String> {
    if state.operation_attempts.is_empty() {
        return Ok(state);
    }
    let path = operation_archive_path(codex_home, thread_id)?;
    migrate_operation_attempts_at(&path, state, |staged, archive| {
        std::io::copy(staged, archive)
    })
}

fn migrate_operation_attempts_at(
    path: &Path,
    mut state: ToolHistoryState,
    append: impl FnOnce(&mut std::fs::File, &mut std::fs::File) -> std::io::Result<u64>,
) -> Result<ToolHistoryState, String> {
    let mut batch = None;
    for (operation, attempts) in &mut state.operation_attempts {
        attempts.try_archive(operation, |attempt| {
            let batch = match &mut batch {
                Some(batch) => batch,
                batch @ None => batch.insert(OperationMigrationBatch::open(path)?),
            };
            attempt.archive(batch.stage(attempt)?);
            Ok(())
        })?;
    }
    if let Some(batch) = batch {
        batch.commit(append)?;
    }
    Ok(state)
}

/// Migration alone needs to re-find durable bytes after losing its checkpoint
/// publication race or being interrupted. Persist planned locators before any
/// append. The plan is never a read authority: reuse checks the exact digest
/// against the archive and commit flushes even an all-reused batch.
struct OperationMigrationBatch<'a> {
    path: &'a Path,
    directory: &'a Path,
    _transaction: codex_file_system::AtomicWriteLock,
    archive: Option<std::fs::File>,
    // Find duplicates in both the existing archive and the staged suffix.
    plan: BTreeMap<String, u64>,
    staged_digests: BTreeSet<String>,
    staged: Option<tempfile::NamedTempFile>,
    start: u64,
    end: u64,
}

impl<'a> OperationMigrationBatch<'a> {
    fn open(path: &'a Path) -> Result<Self, String> {
        let directory = path.parent().ok_or("operation archive has no parent directory")?;
        std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
        let transaction = codex_file_system::acquire_atomic_write_lock(path)
            .map_err(|error| error.to_string())?;
        let archive = open_operation_archive_for_append(path, /*read*/ true)?;
        let start = archive.as_ref().map(std::fs::File::metadata).transpose()
            .map_err(|error| error.to_string())?.map_or(0, |metadata| metadata.len());
        let plan = match codex_file_system::open_regular_file_no_follow(&path.with_extension("attempts-migration")) {
            Ok(file) => match serde_json::from_reader(BufReader::new(file)) {
                Ok(plan) => plan,
                Err(error) if !error.is_io() => {
                    // This is only a deduplication hint. Retain the archive and
                    // rebuild the plan from inline records without trusting any
                    // malformed offsets or overwriting existing archive bytes.
                    tracing::warn!("rebuilding malformed operation archive migration plan");
                    BTreeMap::new()
                }
                Err(error) => return Err(error.to_string()),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error.to_string()),
        };
        Ok(Self {
            path,
            directory,
            _transaction: transaction,
            archive,
            plan,
            staged_digests: BTreeSet::new(),
            staged: None,
            start,
            end: start,
        })
    }

    fn stage(&mut self, attempt: &OperationAttempt) -> Result<ArchivedOperationAttempt, String> {
        let bytes = serde_json::to_vec(attempt).map_err(|error| error.to_string())?;
        let mut record = ArchivedOperationAttempt {
            offset: self.end,
            bytes: bytes.len() as u64,
            sha256: sha256(&bytes),
        };
        if let Some(&offset) = self.plan.get(&record.sha256) {
            record.offset = offset;
            if self.staged_digests.contains(&record.sha256)
                || (record.end().is_some_and(|end| end <= self.start)
                    && self.archive.as_mut().is_some_and(|file| {
                        verify_operation_attempt_range(file, &record).is_ok()
                    }))
            {
                return Ok(record);
            }
            // An interrupted partial write or replaced archive is not proof of
            // these bytes. Preserve existing offsets and append a new copy.
            record.offset = self.end;
        }
        let staged = match &mut self.staged {
            Some(staged) => staged,
            staged @ None => staged.insert(
                tempfile::NamedTempFile::new_in(self.directory)
                    .map_err(|error| error.to_string())?,
            ),
        };
        self.end = record.end().ok_or("operation archive range overflow")?;
        staged.as_file_mut().write_all(&bytes).map_err(|error| error.to_string())?;
        self.staged_digests.insert(record.sha256.clone());
        self.plan.insert(record.sha256.clone(), record.offset);
        Ok(record)
    }

    fn commit(
        mut self,
        append: impl FnOnce(&mut std::fs::File, &mut std::fs::File) -> std::io::Result<u64>,
    ) -> Result<(), String> {
        if let Some(mut staged) = self.staged.take() {
            let mut plan = tempfile::NamedTempFile::new_in(self.directory)
                .map_err(|error| error.to_string())?;
            let mut buffer = BufWriter::new(plan.as_file_mut());
            serde_json::to_writer(&mut buffer, &self.plan).map_err(|error| error.to_string())?;
            buffer.flush().map_err(|error| error.to_string())?;
            drop(buffer);
            publish_operation_archive_file(plan, &self.path.with_extension("attempts-migration"), self.directory)?;
            if let Some(archive) = &mut self.archive {
                staged.as_file_mut().rewind().map_err(|error| error.to_string())?;
                let written = append(staged.as_file_mut(), archive).map_err(|error| error.to_string())?;
                if written != self.end - self.start {
                    return Err("incomplete operation archive migration".into());
                }
            } else {
                return publish_operation_archive_file(staged, self.path, self.directory);
            }
        }
        let archive = self.archive.ok_or("missing operation archive")?;
        archive.sync_all().map_err(|error| error.to_string())
    }
}

/// Check existence and extent before publishing references. Exact range
/// authentication belongs to the retrieval and fork consumers, so a normal
/// checkpoint never rereads all historical payload bytes.
async fn validate_operation_archive_extent(
    home: &Path,
    thread_id: &str,
    state: &ToolHistoryState,
) -> Result<(), String> {
    let mut required = 0_u64;
    for record in state.operation_attempts.values().flat_map(|history| history.iter())
        .filter_map(|attempt| attempt.archived_original())
    {
        required = required.max(record.end().ok_or("operation archive range overflow")?);
    }
    if required == 0 {
        return Ok(());
    }
    let path = operation_archive_path(home, thread_id)?;
    tokio::task::spawn_blocking(move || {
        let file = codex_file_system::open_regular_file_no_follow(&path)
            .map_err(|error| format!("operation attempt archive unavailable: {error}"))?;
        if file.metadata().map_err(|error| error.to_string())?.len() < required {
            return Err("incomplete operation attempt archive".into());
        }
        Ok(())
    }).await.map_err(|error| error.to_string())?
}

/// The new thread owns its archive independently, even if the source is
/// later retired. Copy only the referenced prefix and authenticate its rows
/// before any new checkpoint can name their ranges.
pub(super) async fn copy_operation_attempt_archive(
    codex_home: &Path,
    source_thread_id: &str,
    target_thread_id: &str,
    state: ToolHistoryState,
) -> Result<ToolHistoryState, String> {
    let source = operation_archive_path(codex_home, source_thread_id)?;
    let target = operation_archive_path(codex_home, target_thread_id)?;
    let home = codex_home.to_path_buf();
    let target_id = target_thread_id.to_owned();
    tokio::task::spawn_blocking(move || {
        let refs: Vec<_> = state.operation_attempts.values()
            .flat_map(|history| history.iter())
            .filter_map(|attempt| attempt.archived_original())
            .collect();
        if !refs.is_empty() {
            let end = refs.iter().map(|record| record.end().ok_or("operation archive range overflow"))
                .collect::<Result<Vec<_>, _>>()?.into_iter().max().unwrap_or(0);
            let directory = target.parent().ok_or("operation archive has no parent directory")?;
            std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
            let _transaction = codex_file_system::acquire_atomic_write_lock(&target).map_err(|error| error.to_string())?;
            if target.try_exists().map_err(|error| error.to_string())? {
                // The archive may have committed before an interrupted fork
                // returned its checkpoint. Reuse only authenticated rows.
                let mut file = codex_file_system::open_regular_file_no_follow(&target)
                    .map_err(|error| error.to_string())?;
                for record in &refs {
                    verify_operation_attempt_range(&mut file, record)?;
                }
                drop(_transaction);
                return migrate_operation_attempts(&home, &target_id, state);
            }
            let mut reader = codex_file_system::open_regular_file_no_follow(&source)
                .map_err(|error| error.to_string())?;
            let mut staged = tempfile::NamedTempFile::new_in(directory).map_err(|error| error.to_string())?;
            if std::io::copy(&mut (&mut reader).take(end), staged.as_file_mut())
                .map_err(|error| error.to_string())? != end {
                return Err("incomplete source operation attempt archive".into());
            }
            for record in refs {
                verify_operation_attempt_range(staged.as_file_mut(), record)?;
            }
            staged.as_file().sync_all().map_err(|error| error.to_string())?;
            if target.try_exists().map_err(|error| error.to_string())? {
                return Err("target operation attempt archive already exists".into());
            }
            codex_file_system::persist_synced_file(staged, &target, directory).map_err(|error| error.to_string())?;
        }
        migrate_operation_attempts(&home, &target_id, state)
    }).await.map_err(|error| error.to_string())?
}

pub(super) async fn read_operation_attempt_original(
    codex_home: &Path,
    storage_thread_id: &str,
    attempt: Arc<OperationAttempt>,
) -> Result<OperationAttempt, String> {
    if attempt.archived_original().is_none() {
        return Ok(Arc::unwrap_or_clone(attempt));
    }
    let path = operation_archive_path(codex_home, storage_thread_id)?;
    tokio::task::spawn_blocking(move || {
        let mut file = codex_file_system::open_regular_file_no_follow(&path)
            .map_err(|error| error.to_string())?;
        let record = attempt.archived_original().ok_or("missing operation archive locator")?;
        let end = record.end().ok_or("operation archive range overflow")?;
        if file.metadata().map_err(|error| error.to_string())?.len() < end {
            return Err("incomplete operation attempt archive".into());
        }
        file.seek(SeekFrom::Start(record.offset)).map_err(|error| error.to_string())?;
        let mut buffer = Vec::new();
        file.take(record.bytes).read_to_end(&mut buffer).map_err(|error| error.to_string())?;
        if buffer.len() as u64 != record.bytes || sha256(&buffer) != record.sha256 {
            return Err("operation attempt archive range failed authentication".into());
        }
        let original: OperationAttempt = serde_json::from_slice(&buffer).map_err(|error| error.to_string())?;
        if original.thread_id != attempt.thread_id || original.turn_id != attempt.turn_id
            || original.call_id != attempt.call_id || original.operation != attempt.operation
            || original.archived_original().is_some()
        {
            return Err("operation attempt archive origin mismatch".into());
        }
        Ok(original)
    }).await.map_err(|error| error.to_string())?
}

fn verify_operation_attempt_range(
    file: &mut std::fs::File,
    record: &ArchivedOperationAttempt,
) -> Result<(), String> {
    file.seek(SeekFrom::Start(record.offset)).map_err(|error| error.to_string())?;
    let mut digest = Sha256::new();
    let copied = std::io::copy(&mut file.take(record.bytes), &mut DigestWriter(&mut digest))
        .map_err(|error| error.to_string())?;
    if copied != record.bytes || hex::encode(digest.finalize()) != record.sha256 {
        return Err("operation attempt archive range failed authentication".into());
    }
    Ok(())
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

#[cfg(not(windows))]
fn rename_tool_history_for_quarantine(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::fs::rename(source, destination)
}

#[cfg(windows)]
fn rename_tool_history_for_quarantine(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(existing_file: *const u16, new_file: *const u16, flags: u32) -> i32;
    }

    // Both names are in the same directory. Resolve only their parent so the
    // Win32 call supports long paths and moves the named entry, not its target.
    let no_name = || std::io::Error::other("tool-history quarantine path has no parent or file name");
    let parent = std::fs::canonicalize(source.parent().ok_or_else(no_name)?)?;
    let encode = |path: &Path| -> std::io::Result<Vec<u16>> {
        Ok(parent
            .join(path.file_name().ok_or_else(no_name)?)
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect())
    };
    let source = encode(source)?;
    let destination = encode(destination)?;
    // SAFETY: Both paths are live NUL-terminated UTF-16 strings with names
    // generated by this module; no cross-volume copy or replacement is allowed.
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operation_history::OperationAttemptInput;

    const THREAD: &str = "1a83d753-2008-4dbd-96b2-b44ffd3f2370";

    fn legacy_attempt(call_id: &str, bytes: usize) -> OperationAttempt {
        OperationAttempt::new(OperationAttemptInput {
            thread_id: THREAD.into(),
            turn_id: "turn".into(),
            call_id: call_id.into(),
            source: serde_json::Value::Null,
            strategy: codex_tools::ToolName::plain("test"),
            operation: "migration".into(),
            input_revision: Some("input".into()),
            effective_input_known: true,
            parameters: Some(serde_json::Value::String("a".repeat(bytes))),
            backend: serde_json::Value::Null,
            configuration_revision: "config".into(),
            observed_state_revision: "state".into(),
        })
    }

    #[tokio::test]
    async fn migration_reuses_exact_records_after_interruption_and_discarded_publication() {
        let home = tempfile::tempdir().unwrap();
        let path = operation_archive_path(home.path(), THREAD).unwrap();
        // Seed a legacy archive at a nonzero offset; existing bytes cannot be
        // removed even if the later migration fails.
        let seed = legacy_attempt("existing", 2_048);
        let seed_location = archive_operation_attempt_blocking(&path, &seed).unwrap().unwrap();
        let first = legacy_attempt("first", 2_048);
        let second = legacy_attempt("second", 2_048);
        let inline = legacy_attempt("small", 0);
        let mut original = ToolHistoryState::default();
        for attempt in [&first, &second, &inline] {
            assert!(ToolHistoryMutation::RecordOperationAttempt {
                attempt: Box::new(attempt.clone()),
            }.apply(&mut original));
        }
        let first_bytes = serde_json::to_vec(&first).unwrap();
        let fault = migrate_operation_attempts_at(&path, original.clone(), |staged, archive| {
            std::io::copy(&mut staged.take((first_bytes.len() + 5) as u64), archive)?;
            Err(std::io::Error::other("simulated mid-migration interruption"))
        });
        assert!(fault.unwrap_err().contains("simulated mid-migration"));
        let end_after_failure = std::fs::metadata(&path).unwrap().len();
        assert_eq!(end_after_failure, seed_location.bytes + first_bytes.len() as u64 + 5);
        assert!(original.operation_attempts["migration"].iter().all(|row| row.archived_original().is_none()));

        let migrated = migrate_operation_attempts(home.path(), THREAD, original.clone()).unwrap();
        let mut rows = migrated.operation_attempts["migration"].iter();
        let first_row = rows.next().unwrap();
        assert_eq!(first_row.archived_original().unwrap().offset, seed_location.bytes);
        let second_row = rows.next().unwrap();
        assert_eq!(second_row.archived_original().unwrap().offset, end_after_failure);
        assert!(rows.next().unwrap().archived_original().is_none());
        assert!(!migrated.operation_attempts["migration"].needs_migration("migration"));
        for (row, exact) in [(first_row, &first), (second_row, &second)] {
            let loaded = read_operation_attempt_original(home.path(), THREAD, Arc::clone(row))
                .await.unwrap();
            assert_eq!(serde_json::to_value(loaded).unwrap(), serde_json::to_value(exact).unwrap());
        }

        // Lose the migrated state again: startup repair may have abandoned
        // checkpoint publication after discovering a changed ledger.
        let length = std::fs::metadata(&path).unwrap().len();
        let _ = migrate_operation_attempts_at(&path, original, |_, _| {
            panic!("retry rewrote authenticated records")
        }).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), length);
    }
}
