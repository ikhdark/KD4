use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;

use serde_json::Value;
use serde_json::value::RawValue;
use sha2::Digest;
use sha2::Sha256;

use super::CompletedSnapshotEvent;
use super::DurableState;
use super::JOURNAL_HEADER;
use super::JOURNAL_HEADER_V8;
use super::JOURNAL_VERSION;
use super::JournalState;
use super::MAX_DELTA_RECORDS;
use super::MAX_JOURNAL_BYTES;
use super::MAX_SNAPSHOT_BYTES;
use super::Snapshot;
use super::StateChange;
use super::StateRecord;
use super::trim_receipts;
use crate::runtime::MAX_STORED_WRITES;
use crate::runtime::StoredValue;
use crate::runtime::stored_values_with_writes_within_limits;
use crate::session_runtime::CellEvent;
use crate::session_runtime::cell_id_sequence;
use crate::session_runtime::terminal::TERMINAL_CELL_CACHE_CAPACITY;

const CELL_ID_SPACE_EXHAUSTED: &str = "durable cell ID space exhausted";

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
    if cells.len() > TERMINAL_CELL_CACHE_CAPACITY
        || cells.values().any(|event| !matches!(event, CellEvent::Completed { .. } | CellEvent::Terminated { .. }))
        || cells.keys().any(|id| cell_id_sequence(id).is_none())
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
            || cell_id_sequence(&record.cell_id)
                .is_none_or(|sequence| sequence >= snapshot.next_cell_id)
            || !seen.insert(record.cell_id.clone())
            || !matches!(record.event, CellEvent::Completed { .. } | CellEvent::Terminated { .. })
            || (!writes.is_empty() && !matches!(record.event, CellEvent::Completed { .. }))
            || writes.len() > MAX_STORED_WRITES
            || record.completed_cell_order.last() != Some(&record.cell_id)
            || record.completed_cell_order.len() > TERMINAL_CELL_CACHE_CAPACITY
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

impl DurableState {
    pub(in crate::session_runtime) fn open_with_values(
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
        if completed_cells.len() > TERMINAL_CELL_CACHE_CAPACITY
            || completed_cells.iter().any(|(id, event)| {
                cell_id_sequence(id).is_none()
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
            completion_order.sort_by_key(|id| cell_id_sequence(id).unwrap_or(u64::MAX));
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
            .filter_map(|id| cell_id_sequence(id))
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or(CELL_ID_SPACE_EXHAUSTED)?
            .max(snapshot.next_cell_id)
            .max(minimum_cell_id);
        // Reserve a disjoint range before any cell starts. Interrupted cells
        // have uncertain effects and must never alias a new cell after restart.
        let cell_id_limit = first_cell_id
            .checked_add(1u64 << 32)
            .ok_or(CELL_ID_SPACE_EXHAUSTED)?;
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
}
