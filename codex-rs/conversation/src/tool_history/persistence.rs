//! Completed-tool history disk compatibility, replay, load/write admission and durability.

use std::collections::BTreeMap;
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

use super::ArtifactOrigin;
use super::ToolHistoryMutation;
use super::ToolHistoryState;
use super::sha256;

const JOURNAL_VERSION: u8 = 1;
const LEDGER_VERSION: u8 = 1;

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
        Ok(value) if value.history_version() == u64::from(supported) => Ok(value),
        Ok(value) => Err(ToolHistoryJournalLoadError::UnsupportedVersion(value.history_version())),
        Err(error) => {
            // Future schemas and versions outside u8 still need the explicit
            // unsupported outcome. Only failed typed decodes traverse twice.
            if let Ok(header) = serde_json::from_slice::<ToolHistoryVersionHeader>(bytes)
                && header.version != u64::from(supported)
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

enum ToolHistoryRecoverySource {
    CorruptLedger(Option<Vec<u8>>),
    JournalPrefix {
        ledger: Option<Vec<u8>>,
        journal: Vec<u8>,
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
                let outcome = load_tool_history_snapshot(path, journal_path, &mut recovery);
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
        let recovery = recovery.filter(|_| repair);
        match &mut outcome {
            ToolHistoryLoadOutcome::Loaded(state)
            | ToolHistoryLoadOutcome::RecoveredJournalPrefix { state, .. } => {
                hydrate_legacy_artifact_directories(codex_home, thread_id, state).await;
            }
            _ => {}
        }
        let Some(source) = recovery else {
            return outcome;
        };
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
        ) => match read_tool_history_source(ledger_path) {
            Ok(current) if current == ledger => {
                let quarantine_path = corrupt_ledger_quarantine_path(path);
                std::fs::rename(&*path, &quarantine_path).map(|()| {
                    *error = format!(
                        "{error}; quarantined from {} to {}",
                        path.display(),
                        quarantine_path.display()
                    );
                    *path = quarantine_path;
                    *source_retired = true;
                })
            }
            Ok(_) => return None,
            Err(error) => Err(error),
        }.map_err(|error| error.to_string()),
        (
            ToolHistoryLoadOutcome::RecoveredJournalPrefix { state, error, source_retired, .. },
            ToolHistoryRecoverySource::JournalPrefix { ledger, journal, sequences },
        ) => {
            let current = read_tool_history_source(ledger_path)
                .and_then(|current_ledger| {
                    if current_ledger != ledger {
                        return Ok(false);
                    }
                    read_tool_history_source(journal_path).map(|current| current == Some(journal))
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
    let ledger = match read_tool_history_source(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return ToolHistoryLoadOutcome::IoFailure {
                path,
                error: error.to_string(),
            };
        }
    };
    // Ledger replacement and journal append/retirement share this transaction.
    // Capture both inputs before releasing it; the child can replay the immutable
    // bytes and read artifacts (which have their own verification) independently.
    let journal = read_tool_history_source(&journal_path);
    drop(transaction);
    let checkpoint_exists = ledger.is_some();
    let (mut state, mut journal_sequences) = match ledger.as_deref() {
        Some(bytes) => {
            match decode_tool_history_version::<ToolHistoryLedgerFile>(bytes, LEDGER_VERSION) {
                Ok(mut file) => {
                    // Ordered recovery mutations need origins, not expensive
                    // receipt derivation. Derive final candidates after replay.
                    file.state.rebuild_artifact_index();
                    (file.state, file.journal_sequences)
                }
                Err(ToolHistoryJournalLoadError::UnsupportedVersion(found)) => {
                    return ToolHistoryLoadOutcome::UnsupportedVersion {
                        path,
                        found,
                        supported: LEDGER_VERSION,
                    };
                }
                Err(error) => {
                    *recovery = Some(ToolHistoryRecoverySource::CorruptLedger(ledger));
                    return ToolHistoryLoadOutcome::Corrupt {
                        path,
                        error: format!("{error:?}"),
                        source_retired: false,
                    };
                }
            }
        }
        None => (ToolHistoryState::default(), BTreeMap::new()),
    };
    match journal {
        Ok(Some(bytes)) => {
            match replay_tool_history_journal_bytes(
                &journal_path,
                &bytes,
                &mut state,
                &mut journal_sequences,
                true,
                |_, _, _| {},
            ) {
                Ok(()) => {}
                Err(ToolHistoryJournalLoadError::Corrupt(error)) => {
                    // Replay applied each checksummed record before the invalid
                    // one, a state that was durably reached, as with a torn tail.
                    state.refresh_derived_and_indexes();
                    *recovery = Some(ToolHistoryRecoverySource::JournalPrefix {
                        ledger,
                        journal: bytes,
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
        }
        Ok(None) if !checkpoint_exists => return ToolHistoryLoadOutcome::Missing,
        Ok(None) => {}
        Err(error) => {
            return ToolHistoryLoadOutcome::IoFailure {
                path: journal_path,
                error: error.to_string(),
            };
        }
    }
    state.refresh_derived_and_indexes();
    ToolHistoryLoadOutcome::Loaded(state)
}

fn read_tool_history_source(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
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
    for (id, expected_bytes, expected_sha) in directories {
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
        if bytes.len() as u64 != expected_bytes || sha256(&bytes) != expected_sha {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        let Some(items) = value["items"].as_array() else {
            continue;
        };
        state.artifact_directory_members.insert(
            id,
            items
                .iter()
                .filter_map(|pin| pin["artifact_id"].as_str().map(str::to_string))
                .collect(),
        );
    }
}

fn replay_tool_history_journal(
    path: &Path,
    checkpoint_sequences: &mut BTreeMap<String, u64>,
    on_record: impl FnMut(&str, u64, &str),
) -> Result<(), ToolHistoryJournalLoadError> {
    let bytes = read_tool_history_source(path)
        .map_err(|error| ToolHistoryJournalLoadError::Io(error.to_string()))?;
    if let Some(bytes) = bytes {
        replay_tool_history_journal_bytes(
            path,
            &bytes,
            &mut ToolHistoryState::default(),
            checkpoint_sequences,
            false,
            on_record,
        )?;
    }
    Ok(())
}

fn replay_tool_history_journal_bytes(
    path: &std::path::Path,
    bytes: &[u8],
    state: &mut ToolHistoryState,
    checkpoint_sequences: &mut BTreeMap<String, u64>,
    apply: bool,
    mut on_record: impl FnMut(&str, u64, &str),
) -> Result<(), ToolHistoryJournalLoadError> {
    let mut offset = 0_usize;
    let mut writer_sequences = BTreeMap::<String, u64>::new();
    while let Some(relative_end) = memchr::memchr(b'\n', &bytes[offset..]) {
        let end = offset + relative_end;
        let line = &bytes[offset..end];
        offset = end + 1;
        if line.is_empty() {
            continue;
        }
        let record =
            decode_tool_history_version::<ToolHistoryJournalRecord>(line, JOURNAL_VERSION)?;
        if record.version != JOURNAL_VERSION {
            return Err(ToolHistoryJournalLoadError::UnsupportedVersion(u64::from(
                record.version,
            )));
        }
        let checksum = tool_history_journal_checksum(
            record.writer_id.as_str(),
            record.sequence,
            &record.mutation,
        )
        .map_err(ToolHistoryJournalLoadError::Corrupt)?;
        if checksum != record.checksum_sha256 && !matches_legacy_scope_checksum(line, &record)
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
    if offset != bytes.len() {
        tracing::warn!(target: "codex_core::tool_history",
            path = %path.display(),
            trailing_bytes = bytes.len() - offset,
            "ignoring incomplete trailing completed-tool history journal record"
        );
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
        && tool_history_journal_checksum(&record.writer_id, record.sequence, original.mutation)
            .is_ok_and(|checksum| checksum == record.checksum_sha256)
}

fn tool_history_journal_checksum(
    writer_id: &str,
    sequence: u64,
    mutation: &(impl Serialize + ?Sized),
) -> Result<String, String> {
    let mut hasher = Sha256::new();
    serde_json::to_writer(
        DigestWriter(&mut hasher),
        &ToolHistoryJournalChecksumRef {
            version: JOURNAL_VERSION,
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
    persist_tool_history_state_with_writer(codex_home, thread_id, state, Arc::default()).await
}

pub async fn persist_tool_history_state_with_writer(
    codex_home: &std::path::Path,
    thread_id: &str,
    state: &ToolHistoryState,
    writer: Arc<std::sync::Mutex<ToolHistoryJournalWriter>>,
) -> Result<(), String> {
    codex_tool_artifacts::sync_tool_output_artifacts(codex_home, thread_id)
        .await
        .map_err(|error| format!("failed to sync checkpoint artifacts: {error}"))?;
    let path = ledger_path(codex_home, thread_id);
    let journal_path = journal_path(codex_home, thread_id);
    let state = state.clone();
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
            let mut sequences = read_checkpoint_sequences(&path)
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

fn read_checkpoint_sequences(path: &Path) -> Result<BTreeMap<String, u64>, ToolHistoryJournalLoadError> {
    let bytes = read_tool_history_source(path)
        .map_err(|error| ToolHistoryJournalLoadError::Io(error.to_string()))?;
    match bytes {
        Some(bytes) => Ok(decode_tool_history_version::<CheckpointSequences>(&bytes, LEDGER_VERSION)?
            .journal_sequences),
        None => Ok(BTreeMap::new()),
    }
}

fn commit_tool_history_checkpoint(
    path: &Path,
    journal_path: &Path,
    state: &ToolHistoryState,
    journal_sequences: &BTreeMap<String, u64>,
    quarantine_corrupt_journal: bool,
) -> Result<(), String> {
    let bytes = serde_json::to_vec(&ToolHistoryLedgerRef {
        version: LEDGER_VERSION,
        journal_sequences,
        state,
    })
    .map_err(|err| format!("failed to serialize tool-history ledger: {err}"))?;
    let directory = path
        .parent()
        .ok_or_else(|| "tool-history ledger has no parent directory".to_string())?;
    let mut temp = tempfile::NamedTempFile::new_in(directory)
        .map_err(|err| format!("failed to create tool-history ledger temporary: {err}"))?;
    temp.write_all(&bytes)
        .map_err(|err| format!("failed to write tool-history ledger: {err}"))?;
    temp.as_file_mut()
        .sync_all()
        .map_err(|err| format!("failed to sync tool-history ledger: {err}"))?;
    codex_file_system::persist_synced_file(temp, path, directory)
        .map_err(|err| format!("failed to commit tool-history ledger: {err}"))?;
    // Commit first: a crash before retiring the source replays only records
    // beyond this checkpoint's sequence boundary, never loses its prefix.
    let retire = if quarantine_corrupt_journal {
        std::fs::rename(journal_path, corrupt_ledger_quarantine_path(journal_path))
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
        // v1 bytes without serializing the potentially large mutation twice.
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
        let mut matched_records = 0;
        let mut sequences = if let Some(sources) = writer.validated_sources.take().filter(matching) {
            sources.sequences
        } else {
            let mut sequences = read_checkpoint_sequences(&ledger)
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
    let _ = directory; // The Windows checkpoint rename uses write-through.
    Ok(())
}
