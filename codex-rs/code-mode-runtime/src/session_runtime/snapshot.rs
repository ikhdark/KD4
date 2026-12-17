use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::BufWriter;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::value::RawValue;
use sha2::Digest;
use sha2::Sha256;
use tempfile::NamedTempFile;

use super::CellEvent;
use crate::runtime::MAX_SESSION_STORED_VALUE_BYTES;
use crate::runtime::MAX_SESSION_STORED_VALUES;
use crate::runtime::StoredValue;
use crate::runtime::apply_stored_value_writes;
use crate::runtime::stored_values_with_writes_within_limits;

const MAX_SNAPSHOT_BYTES: usize =
    MAX_SESSION_STORED_VALUE_BYTES + crate::runtime::MAX_BUFFERED_OUTPUT_BYTES + 128 * 1024;
const JOURNAL_HEADER_V8: &[u8] = b"KD4-CODE-MODE-STATE-8\n";
const JOURNAL_HEADER: &[u8] = b"KD4-CODE-MODE-STATE-9\n";
const JOURNAL_VERSION: u32 = 9;
const _: () = assert!(JOURNAL_HEADER.len() == JOURNAL_HEADER_V8.len());
const FRAME_OVERHEAD: usize = 66; // SHA-256 hex, space, and LF
const MAX_JOURNAL_BYTES: usize = 2 * MAX_SNAPSHOT_BYTES + 256 * 1024;
const MAX_DELTA_RECORDS: usize = 256;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[serde(bound(deserialize = "V: Deserialize<'de>, E: Deserialize<'de>, P: Deserialize<'de>"))]
struct Snapshot<V, E = CellEvent, P = Value> {
    version: u32,
    revision: u64,
    completed_call_id: String,
    values: BTreeMap<String, V>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    presentations: BTreeMap<String, P>,
    #[serde(default, deserialize_with = "deserialize_completed_cells")]
    completed_cells: Option<BTreeMap<String, E>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    completed_cell_order: Vec<String>,
    #[serde(default)]
    next_cell_id: u64,
}

// Only a missing field should become None. Explicit null must still fail as a map.
fn deserialize_completed_cells<'de, D, E>(
    deserializer: D,
) -> Result<Option<BTreeMap<String, E>>, D::Error>
where
    D: serde::Deserializer<'de>,
    E: Deserialize<'de>,
{
    BTreeMap::deserialize(deserializer).map(Some)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ReceiptRecord<E> {
    revision: u64,
    completed_call_id: String,
    cell_id: String,
    event: E,
    completed_cell_order: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[serde(bound(deserialize = "E: Deserialize<'de>, V: Deserialize<'de>, P: Deserialize<'de>"))]
struct StateRecord<E, V, P> {
    receipt: ReceiptRecord<E>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    writes: BTreeMap<String, StateChange<V, P>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
#[serde(bound(deserialize = "V: Deserialize<'de>, P: Deserialize<'de>"))]
enum StateChange<V, P> {
    Set {
        value: V,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_present"
        )]
        presentation: Option<P>,
    },
    Delete,
}

// Missing presentation metadata differs from explicitly present JSON null.
fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

fn restore_stored_value(
    key: &str,
    value: &RawValue,
    presentation: Option<Value>,
) -> Result<StoredValue, String> {
    // Decode each raw value in its own bounded parser, just as for store().
    let value = serde_json::from_str(value.get()).map_err(|error| {
        format!("named-state snapshot value {key:?} is invalid; no cell started: {error}")
    })?;
    Ok(StoredValue::new(key, value).with_presentation(presentation))
}

fn restore_checkpoint_values(
    snapshot: &mut Snapshot<Box<RawValue>>,
) -> Result<HashMap<String, StoredValue>, String> {
    let mut presentations = std::mem::take(&mut snapshot.presentations);
    std::mem::take(&mut snapshot.values)
        .into_iter()
        .map(|(key, value)| {
            let stored = restore_stored_value(&key, &value, presentations.remove(&key))?;
            Ok((key, stored))
        })
        .collect()
}

fn frame_payload(frame: &[u8]) -> Result<&[u8], String> {
    let frame = frame.strip_suffix(b"\n").ok_or("incomplete journal frame")?;
    let (prefix, payload) = frame.split_at_checked(65).ok_or("invalid journal frame")?;
    if prefix[64] != b' ' || prefix[..64] != hex::encode(Sha256::digest(payload)).as_bytes()[..] {
        return Err("journal frame checksum mismatch".into());
    }
    Ok(payload)
}

fn write_frame(file: &mut File, payload: &[u8]) -> Result<(), String> {
    file.write_all(hex::encode(Sha256::digest(payload)).as_bytes())
        .and_then(|()| file.write_all(b" "))
        .and_then(|()| file.write_all(payload))
        .and_then(|()| file.write_all(b"\n"))
        .map_err(|error| error.to_string())
}

// A new checkpoint is still private. Backpatching the checksum lets us
// stream a single serialization through disk instead of retaining a second
// complete snapshot in memory before the precommit sync.
fn write_checkpoint(file: &mut File, snapshot: &impl Serialize) -> Result<u64, String> {
    file.write_all(JOURNAL_HEADER)
        .and_then(|()| file.write_all(&[b'0'; 64]))
        .and_then(|()| file.write_all(b" "))
        .map_err(|error| error.to_string())?;
    let (checksum, bytes) = {
        let mut writer = CheckpointWriter {
            inner: BufWriter::new(&mut *file),
            checksum: Sha256::new(),
            bytes: 0,
        };
        serde_json::to_writer(&mut writer, snapshot).map_err(|error| error.to_string())?;
        writer.flush().map_err(|error| error.to_string())?;
        (writer.checksum.finalize(), writer.bytes)
    };
    file.write_all(b"\n")
        .and_then(|()| file.seek(SeekFrom::Start(JOURNAL_HEADER.len() as u64)))
        .and_then(|_| file.write_all(hex::encode(checksum).as_bytes()))
        .map_err(|error| error.to_string())?;
    Ok((JOURNAL_HEADER.len() + bytes + FRAME_OVERHEAD) as u64)
}

struct CheckpointWriter<'a> {
    inner: BufWriter<&'a mut File>,
    checksum: Sha256,
    bytes: usize,
}

impl Write for CheckpointWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.bytes.saturating_add(buf.len()) > MAX_SNAPSHOT_BYTES {
            return Err(std::io::Error::other(
                "named-state journal checkpoint exceeds its byte limit",
            ));
        }
        let written = self.inner.write(buf)?;
        self.checksum.update(&buf[..written]);
        self.bytes += written;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

type LoadedJournal = (Snapshot<Box<RawValue>>, HashMap<String, StoredValue>);

fn load_journal(
    journal: &[u8],
    version: u32,
) -> Result<LoadedJournal, String> {
    let mut frames = journal.split_inclusive(|byte| *byte == b'\n');
    let checkpoint = frames.next().ok_or("missing journal checkpoint")?;
    let payload = frame_payload(checkpoint)?;
    if payload.len() > MAX_SNAPSHOT_BYTES {
        return Err("journal checkpoint exceeds its byte limit".into());
    }
    let mut snapshot: Snapshot<Box<RawValue>> =
        serde_json::from_slice(payload).map_err(|error| error.to_string())?;
    if snapshot.version != version {
        return Err("unsupported journal checkpoint version".into());
    }
    let mut values = restore_checkpoint_values(&mut snapshot)?;
    if !stored_values_with_writes_within_limits(&HashMap::new(), &values) {
        return Err("named-state journal checkpoint exceeds the session storage limit".into());
    }
    let Some(cells) = snapshot.completed_cells.as_mut() else {
        return Err("missing completed-cell checkpoint".into());
    };
    let mut seen = cells.keys().cloned().collect::<HashSet<_>>();
    if cells.len() > super::TERMINAL_CELL_CACHE_CAPACITY
        || cells.values().any(|event| !matches!(event, CellEvent::Completed { .. } | CellEvent::Terminated { .. }))
        || cells.keys().any(|id| super::cell_id_sequence(id).is_none())
        || snapshot.completed_cell_order.len() != cells.len()
        || snapshot.completed_cell_order.iter().collect::<HashSet<_>>().len() != cells.len()
        || snapshot.completed_cell_order.iter().any(|id| !cells.contains_key(id))
    {
        return Err("invalid completed-cell journal checkpoint".into());
    }
    for (index, frame) in frames.enumerate() {
        if !frame.ends_with(b"\n") {
            // A process crash can leave one incomplete append. Opening always
            // publishes a new checkpoint and reservation before any new writes.
            break;
        }
        if index == MAX_DELTA_RECORDS {
            return Err("journal exceeds its receipt count limit".into());
        }
        let payload = frame_payload(frame)?;
        if payload.len() > MAX_SNAPSHOT_BYTES {
            return Err("journal receipt exceeds its byte limit".into());
        }
        let (record, writes) = if version == 8 {
            let receipt = serde_json::from_slice(payload).map_err(|error| error.to_string())?;
            (receipt, BTreeMap::new())
        } else {
            let StateRecord { receipt, writes }: StateRecord<CellEvent, Box<RawValue>, Value> =
                serde_json::from_slice(payload).map_err(|error| error.to_string())?;
            (receipt, writes)
        };
        if snapshot.revision.checked_add(1) != Some(record.revision)
            || super::cell_id_sequence(&record.cell_id)
                .is_none_or(|sequence| sequence >= snapshot.next_cell_id)
            || !seen.insert(record.cell_id.clone())
            || !matches!(record.event, CellEvent::Completed { .. } | CellEvent::Terminated { .. })
            || (!writes.is_empty() && !matches!(record.event, CellEvent::Completed { .. }))
            || writes.len() > 2 * MAX_SESSION_STORED_VALUES
            || record.completed_cell_order.last() != Some(&record.cell_id)
            || record.completed_cell_order.len() > super::TERMINAL_CELL_CACHE_CAPACITY
        {
            return Err("invalid journal receipt ordering or identity".into());
        }
        cells.insert(record.cell_id, record.event);
        let retained = record.completed_cell_order.iter().collect::<HashSet<_>>();
        if retained.len() != record.completed_cell_order.len()
            || retained.iter().any(|id| !cells.contains_key(*id))
        {
            return Err("invalid journal receipt retention".into());
        }
        cells.retain(|id, _| retained.contains(id));
        if !writes.is_empty() {
            for (key, change) in writes {
                match change {
                    StateChange::Set { value, presentation } => {
                        let stored = restore_stored_value(&key, &value, presentation)?;
                        values.insert(key, stored);
                    }
                    StateChange::Delete => {
                        values.remove(&key);
                    }
                }
            }
            if !stored_values_with_writes_within_limits(&HashMap::new(), &values) {
                return Err("named-state journal receipt exceeds the session storage limit".into());
            }
        }
        snapshot.revision = record.revision;
        snapshot.completed_call_id = record.completed_call_id;
        snapshot.completed_cell_order = record.completed_cell_order;
    }
    Ok((snapshot, values))
}

/// One thread owns the snapshot for the lifetime of its runtime. A replacement
/// host may acquire it after a crash; it restores values, never live cells.
pub(super) struct DurableState {
    pub(super) path: PathBuf,
    lease: Mutex<Option<File>>,
    revision: AtomicU64,
    completed_cells: Mutex<BTreeMap<String, Arc<CompletedSnapshotEvent>>>,
    journal: Mutex<JournalState>,
    pub(super) first_cell_id: u64,
    pub(super) cell_id_limit: u64,
}

#[derive(Default)]
struct JournalState {
    bytes: u64,
    delta_count: usize,
    checkpoint_required: bool,
    uncertain: bool,
}

enum StagedWrite {
    Checkpoint { file: NamedTempFile, bytes: u64 },
    Append { payload: Vec<u8>, expected_bytes: u64 },
}

pub(super) struct StagedSnapshot {
    write: StagedWrite,
    revision: u64,
    completed_cells: BTreeMap<String, Arc<CompletedSnapshotEvent>>,
}

// Durable custody shares both the event and its wire representation.
pub(super) struct CompletedSnapshotEvent {
    event: Arc<CellEvent>,
    serialized: Box<serde_json::value::RawValue>,
    replay_bytes: usize,
    completion_order: u64,
}

impl CompletedSnapshotEvent {
    pub(super) fn read(&self) -> CellEvent {
        self.event.as_ref().clone()
    }

    pub(super) fn replay_bytes(&self) -> usize {
        self.replay_bytes
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.replay_bytes.saturating_add(self.serialized.get().len())
    }

    pub(super) fn completion(&self) -> Option<bool> {
        super::terminal_completion(&self.event)
    }

    fn new(event: Arc<CellEvent>, completion_order: u64) -> Result<Arc<Self>, String> {
        let serialized =
            serde_json::value::to_raw_value(event.as_ref()).map_err(|error| error.to_string())?;
        let replay_bytes = super::cell_event_resident_bytes(&event);
        Ok(Arc::new(Self {
            event,
            serialized,
            replay_bytes,
            completion_order,
        }))
    }
}

fn trim_receipts(completed_cells: &mut BTreeMap<String, Arc<CompletedSnapshotEvent>>) {
    // Preserve the newest receipt exactly, including artifact references.
    while completed_cells.len() > super::TERMINAL_CELL_CACHE_CAPACITY
        || (completed_cells.len() > 1
            && completed_cells.values().fold(0usize, |total, event| {
                total.saturating_add(event.retained_bytes())
            }) > super::TERMINAL_CELL_CACHE_MAX_BYTES)
    {
        let Some((id, _)) = completed_cells.iter().min_by_key(|(_, event)| event.completion_order)
        else {
            break;
        };
        let id = id.clone();
        completed_cells.remove(&id);
    }
}

impl DurableState {
    /// Release ownership only after the session fences and drains storage.
    pub(super) fn relinquish_lease(&self) {
        let lease = self.lease.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        drop(lease);
    }


    pub(super) fn open_with_values(
        path: PathBuf,
        initial_values: HashMap<String, StoredValue>,
        minimum_cell_id: u64,
    ) -> Result<(Self, HashMap<String, StoredValue>), String> {
        if !path.is_absolute() {
            return Err("named-state snapshot path must be host-selected and absolute".into());
        }
        let parent = path.parent().ok_or("snapshot path has no parent")?;
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        let lease = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path.with_extension("lock"))
            .map_err(|error| error.to_string())?;
        fs2::FileExt::try_lock_exclusive(&lease).map_err(|error| {
            format!("named-state snapshot is owned by another runtime: {error}")
        })?;
        if parent
            .file_name()
            .is_some_and(|name| name == "code-mode-state")
        {
            let home = parent.parent().ok_or("snapshot has no home")?;
            let id = path.file_stem().ok_or("snapshot has no thread identity")?;
            if home
                .join("tool-history")
                .join(id)
                .with_extension("retired")
                .try_exists()
                .map_err(|error| error.to_string())?
            {
                return Err("thread storage was permanently retired".into());
            }
        }
        let (mut snapshot, replayed_values) = match File::open(&path) {
            Ok(mut file) => {
                if !initial_values.is_empty() {
                    return Err(
                        "existing named-state snapshot cannot replace in-memory values".into(),
                    );
                }
                let mut bytes = Vec::new();
                (&mut file).take(JOURNAL_HEADER.len() as u64)
                    .read_to_end(&mut bytes)
                    .map_err(|error| error.to_string())?;
                let version = if bytes == JOURNAL_HEADER {
                    Some(JOURNAL_VERSION)
                } else if bytes == JOURNAL_HEADER_V8 {
                    Some(8)
                } else {
                    None
                };
                let max_bytes = if version.is_some() {
                    MAX_JOURNAL_BYTES
                } else {
                    MAX_SNAPSHOT_BYTES
                };
                file.take((max_bytes + 1 - bytes.len()) as u64)
                    .read_to_end(&mut bytes)
                    .map_err(|error| error.to_string())?;
                if let Some(version) = version {
                    if bytes.len() > MAX_JOURNAL_BYTES {
                        return Err("named-state journal exceeds its byte limit".into());
                    }
                    let (snapshot, values) = load_journal(&bytes[JOURNAL_HEADER.len()..], version)
                        .map_err(|error| {
                            format!("named-state journal is invalid; no cell started: {error}")
                        })?;
                    (snapshot, Some(values))
                } else {
                    if bytes.len() > MAX_SNAPSHOT_BYTES {
                        return Err("named-state snapshot exceeds its byte limit".into());
                    }
                    let snapshot: Snapshot<Box<RawValue>> =
                        serde_json::from_slice(&bytes).map_err(|error| {
                            format!("named-state snapshot is invalid; no cell started: {error}")
                        })?;
                    if !matches!(snapshot.version, 1..=7) {
                        return Err(
                            "unsupported named-state snapshot version; no cell started".into()
                        );
                    }
                    (snapshot, None)
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (Snapshot {
                version: JOURNAL_VERSION,
                revision: 0,
                completed_call_id: String::new(),
                values: BTreeMap::new(),
                presentations: BTreeMap::new(),
                completed_cells: Some(BTreeMap::new()),
                completed_cell_order: Vec::new(),
                next_cell_id: 1,
            }, None),
            Err(error) => return Err(error.to_string()),
        };
        let completed_cells = match snapshot.completed_cells.take() {
            Some(cells) => cells,
            None if snapshot.version < 7 => BTreeMap::new(),
            None => {
                return Err(
                    "invalid completed-cell snapshot: missing completed_cells; no cell started"
                        .into(),
                );
            }
        };
        if completed_cells.len() > super::TERMINAL_CELL_CACHE_CAPACITY
            || completed_cells.iter().any(|(id, event)| {
                super::cell_id_sequence(id).is_none()
                    || !matches!(
                        event,
                        CellEvent::Completed { .. } | CellEvent::Terminated { .. }
                    )
            })
        {
            return Err("invalid completed-cell snapshot; no cell started".into());
        }
        let mut completion_order = std::mem::take(&mut snapshot.completed_cell_order);
        if snapshot.version < 6 && completion_order.is_empty() {
            // Legacy snapshots did not record completion chronology. Preserve
            // their allocation-order fallback, never infer order from map keys.
            completion_order = completed_cells.keys().cloned().collect();
            completion_order.sort_by_key(|id| super::cell_id_sequence(id).unwrap_or(u64::MAX));
        }
        let order_len = completion_order.len();
        let order = completion_order
            .into_iter()
            .enumerate()
            .map(|(index, id)| (id, index as u64))
            .collect::<BTreeMap<_, _>>();
        if order.len() != order_len
            || order.len() != completed_cells.len()
            || order.keys().ne(completed_cells.keys())
        {
            return Err("invalid completed-cell order; no cell started".into());
        }
        let mut values = match replayed_values {
            Some(values) => values,
            None => restore_checkpoint_values(&mut snapshot)?,
        };
        values.extend(initial_values);
        if !stored_values_with_writes_within_limits(&HashMap::new(), &values) {
            return Err("named-state snapshot exceeds the session storage limit".into());
        }
        let first_cell_id = completed_cells
            .keys()
            .filter_map(|id| super::cell_id_sequence(id))
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("durable cell ID space exhausted")?
            .max(snapshot.next_cell_id)
            .max(minimum_cell_id);
        // Reserve a disjoint range before any cell starts. Interrupted cells
        // have uncertain effects and must never alias a new cell after restart.
        let cell_id_limit = first_cell_id
            .checked_add(1u64 << 32)
            .ok_or("durable cell ID space exhausted")?;
        let mut completed_cells = completed_cells
            .into_iter()
            .map(|(id, event)| {
                CompletedSnapshotEvent::new(Arc::new(event), order[&id]).map(|event| (id, event))
            })
            .collect::<Result<_, _>>()?;
        // Legacy snapshots charged only one of the two retained representations.
        trim_receipts(&mut completed_cells);
        let state = Self {
            path,
            lease: Mutex::new(Some(lease)),
            revision: AtomicU64::new(snapshot.revision),
            completed_cells: Mutex::new(completed_cells),
            journal: Mutex::new(JournalState::default()),
            first_cell_id,
            cell_id_limit,
        };
        // The reservation already requires an atomic checkpoint. Upgrade validated
        // old state here, and discard any ignored incomplete suffix at the same time.
        let reservation = state.stage_state(
            snapshot.completed_call_id,
            values.clone(),
            state
                .completed_cells
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        )?;
        state.publish(reservation)?;
        Ok((state, values))
    }

    pub(super) fn completed_cells(&self) -> Vec<(String, Arc<CompletedSnapshotEvent>)> {
        let cells = self
            .completed_cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut ordered = cells.iter().collect::<Vec<_>>();
        ordered.sort_by_key(|(_, event)| event.completion_order);
        ordered
            .into_iter()
            .map(|(id, event)| (id.clone(), Arc::clone(event)))
            .collect()
    }

    pub(super) fn completed_cell(&self, cell_id: &str) -> Option<Arc<CompletedSnapshotEvent>> {
        self.completed_cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(cell_id)
            .cloned()
    }

    /// Prepare off the async runtime before the commit barrier. A delta is
    /// serialized in memory; a checkpoint syncs a private file. Neither changes
    /// the published state until the barrier admits publication.
    pub(super) fn stage(
        &self,
        completed_call_id: String,
        mut values: HashMap<String, StoredValue>,
        cell_id: String,
        event: Arc<CellEvent>,
        writes: HashMap<String, StoredValue>,
    ) -> Result<StagedSnapshot, String> {
        let mut completed_cells = self
            .completed_cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let completion_order = completed_cells
            .values()
            .map(|event| event.completion_order)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("completion order exhausted")?;
        let receipt = CompletedSnapshotEvent::new(event, completion_order)?;
        completed_cells.insert(cell_id.clone(), Arc::clone(&receipt));
        trim_receipts(&mut completed_cells);
        {
            let journal = self.journal.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if journal.uncertain {
                return Err("previous journal append was not confirmed; reopen durable state before writing".into());
            }
            if !journal.checkpoint_required && journal.delta_count < MAX_DELTA_RECORDS {
                let revision = self.next_revision()?;
                let record = StateRecord {
                    receipt: ReceiptRecord {
                        revision,
                        completed_call_id: completed_call_id.clone(),
                        cell_id,
                        event: receipt.serialized.as_ref(),
                        completed_cell_order: ordered_receipt_ids(&completed_cells),
                    },
                    writes: writes
                        .iter()
                        .map(|(key, value)| {
                            let change = if value.deleted {
                                StateChange::Delete
                            } else {
                                StateChange::Set {
                                    value: value.serialized.as_deref().ok_or(
                                        "stored value has no serialized representation",
                                    )?,
                                    presentation: value.presentation.as_deref(),
                                }
                            };
                            Ok((key.clone(), change))
                        })
                        .collect::<Result<BTreeMap<_, _>, String>>()?,
                };
                let payload = serde_json::to_vec(&record).map_err(|error| error.to_string())?;
                if payload.len() <= MAX_SNAPSHOT_BYTES
                    && journal.bytes.saturating_add((payload.len() + FRAME_OVERHEAD) as u64)
                        <= MAX_JOURNAL_BYTES as u64
                    && checkpoint_may_fit(
                        payload.len(),
                        &completed_cells,
                        &receipt,
                        &values,
                        &writes,
                    )
                {
                    return Ok(StagedSnapshot {
                        write: StagedWrite::Append { payload, expected_bytes: journal.bytes },
                        revision,
                        completed_cells,
                    });
                }
            }
        }
        apply_stored_value_writes(&mut values, writes);
        self.stage_state(completed_call_id, values, completed_cells)
    }

    fn stage_state(
        &self,
        completed_call_id: String,
        values: HashMap<String, StoredValue>,
        completed_cells: BTreeMap<String, Arc<CompletedSnapshotEvent>>,
    ) -> Result<StagedSnapshot, String> {
        let revision = self.next_revision()?;
        let completed_cell_order = ordered_receipt_ids(&completed_cells);
        let snapshot = Snapshot {
            version: JOURNAL_VERSION,
            revision,
            completed_call_id,
            presentations: values
                .iter()
                .filter_map(|(key, value)| {
                    value
                        .presentation
                        .as_ref()
                        .map(|metadata| (key.clone(), Arc::clone(metadata)))
                })
                .collect(),
            values: values
                .into_iter()
                .map(|(key, value)| {
                    value
                        .serialized
                        .map(|json| (key, json))
                        .ok_or_else(|| "stored value has no serialized representation".to_string())
                })
                .collect::<Result<BTreeMap<_, _>, _>>()?,
            completed_cells: Some(
                completed_cells
                    .iter()
                    .map(|(id, event)| (id.clone(), event.serialized.as_ref()))
                    .collect(),
            ),
            completed_cell_order,
            next_cell_id: self.cell_id_limit,
        };
        let mut file = NamedTempFile::new_in(self.path.parent().ok_or("snapshot has no parent")?)
            .map_err(|error| error.to_string())?;
        let bytes = write_checkpoint(file.as_file_mut(), &snapshot)?;
        file.as_file().sync_all().map_err(|error| error.to_string())?;
        Ok(StagedSnapshot {
            write: StagedWrite::Checkpoint { file, bytes },
            revision,
            completed_cells,
        })
    }

    fn next_revision(&self) -> Result<u64, String> {
        self.revision.load(Ordering::Acquire).checked_add(1)
            .ok_or_else(|| "named-state revision exhausted".into())
    }

    /// The owned blocking transaction publishes after the atomic in-memory
    /// decision. Until this succeeds, callers must report uncertain durability.
    /// This is process-crash recovery, not guaranteed power-loss durability.
    pub(super) fn publish(&self, staged: StagedSnapshot) -> Result<(), String> {
        let StagedSnapshot {
            write,
            revision,
            completed_cells,
        } = staged;
        let mut journal = self.journal.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        match write {
            StagedWrite::Checkpoint { file, bytes } => {
                // The runtime may already have committed named values in
                // memory. If persistence fails, the next transaction must
                // checkpoint them rather than append a receipt over old values.
                journal.checkpoint_required = true;
                file.persist(&self.path).map_err(|error| error.to_string())?;
                *journal = JournalState { bytes, ..JournalState::default() };
            }
            StagedWrite::Append { payload, expected_bytes } => {
                // Once a write starts, do not append after any uncertain I/O.
                // Restart validates complete frames and replaces a torn suffix.
                if journal.uncertain || journal.bytes != expected_bytes {
                    return Err("named-state journal changed before append".into());
                }
                journal.uncertain = true;
                let mut file = OpenOptions::new().append(true).open(&self.path)
                    .map_err(|error| error.to_string())?;
                if file.metadata().map_err(|error| error.to_string())?.len() != expected_bytes {
                    return Err("named-state journal length changed before append".into());
                }
                write_frame(&mut file, &payload)?;
                file.sync_all().map_err(|error| error.to_string())?;
                journal.bytes += (payload.len() + FRAME_OVERHEAD) as u64;
                journal.delta_count += 1;
                journal.uncertain = false;
            }
        }
        *self
            .completed_cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = completed_cells;
        self.revision.store(revision, Ordering::Release);
        Ok(())
    }
}

// A delta must not admit a state that cannot later be checkpointed. The
// encoded delta includes the newest event, call ID and the receipt order.
// Bound the rest without serializing any of the retained values or events.
fn checkpoint_may_fit(
    delta_bytes: usize,
    cells: &BTreeMap<String, Arc<CompletedSnapshotEvent>>,
    newest: &Arc<CompletedSnapshotEvent>,
    values: &HashMap<String, StoredValue>,
    writes: &HashMap<String, StoredValue>,
) -> bool {
    // Reserve the fixed checkpoint envelope including its reservation ID.
    let mut bytes = delta_bytes.saturating_add(512);
    for (id, event) in cells {
        // The receipt map repeats each order-list key, its quotes/separators,
        // and the wire representation of all receipts but the newest one.
        bytes = bytes.saturating_add(id.len().saturating_mul(6).saturating_add(4));
        if !Arc::ptr_eq(event, newest) {
            bytes = bytes.saturating_add(event.serialized.get().len());
        }
    }
    // StoredValue charges encoded values, metadata and keys. A checkpoint
    // may repeat a key in the presentation map, plus JSON separators.
    let state_bound = 2 * MAX_SESSION_STORED_VALUE_BYTES + 4 * MAX_SESSION_STORED_VALUES;
    if bytes.saturating_add(state_bound) <= MAX_SNAPSHOT_BYTES {
        return true;
    }
    // Large receipts can still fit small stores. Use a tighter bound without
    // re-encoding value or presentation payloads.
    for (key, value) in values
        .iter()
        .filter(|(key, _)| writes.is_empty() || !writes.contains_key(*key))
        .chain(writes.iter().filter(|(_, value)| !value.deleted))
    {
        bytes = bytes.saturating_add(value.bytes).saturating_add(4);
        if value.presentation.is_some() {
            let repeated_key = key.len().saturating_mul(6).saturating_add(2).min(value.bytes);
            bytes = bytes.saturating_add(repeated_key);
        }
    }
    bytes <= MAX_SNAPSHOT_BYTES
}

fn ordered_receipt_ids(cells: &BTreeMap<String, Arc<CompletedSnapshotEvent>>) -> Vec<String> {
    let mut order = cells.iter().collect::<Vec<_>>();
    order.sort_by_key(|(_, event)| event.completion_order);
    order.into_iter().map(|(id, _)| id.clone()).collect()
}
