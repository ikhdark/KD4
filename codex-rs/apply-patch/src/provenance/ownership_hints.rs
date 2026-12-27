//! Owns the compact ownership hints derived from recorded edits.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;
use serde_json::json;

use super::Edit;
use super::HISTORY;
use super::key;

const MAX_PAGE_RECORDS: usize = 24;

const MAX_PAGE_RECORD_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum HintStatus {
    Unknown,
    RecordedHint,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum UnknownReason {
    UnrecordedChange,
    LineageEvicted,
    AmbiguousOrUnrecordedMutation,
    ObservedContentDoesNotMatchRecordedEdit,
}

struct Hint<'a> {
    path: &'a Path,
    latest: Option<usize>,
    reason: Option<UnknownReason>,
}

#[derive(Serialize)]
struct HintHeader<'a> {
    path: &'a Path,
    status: HintStatus,
    unknown_reason: Option<UnknownReason>,
    producing_agent: Option<&'a str>,
    producing_operation: Option<&'a str>,
}

impl Hint<'_> {
    fn header<'a>(&'a self, edits: &'a [Arc<Edit>]) -> HintHeader<'a> {
        let (status, attributable) = match self.reason {
            Some(_) => (HintStatus::Unknown, None),
            None => (HintStatus::RecordedHint, self.latest.map(|id| &edits[id])),
        };
        HintHeader {
            path: self.path,
            status,
            unknown_reason: self.reason,
            producing_agent: attributable.and_then(|edit| edit.agent.as_deref()),
            producing_operation: attributable.and_then(|edit| edit.operation.as_deref()),
        }
    }
}

#[derive(Serialize)]
struct EditRecord<'a> {
    sequence: u64,
    path: &'a Path,
    agent_id: Option<&'a str>,
    operation_id: Option<&'a str>,
    predecessor: Option<u64>,
    source_predecessor: Option<u64>,
    before_sha256: Option<&'a str>,
    after_sha256: Option<&'a str>,
    ambiguous: bool,
}

impl Edit {
    fn record(&self) -> EditRecord<'_> {
        EditRecord {
            sequence: self.sequence,
            path: &self.path,
            agent_id: self.agent.as_deref(),
            operation_id: self.operation.as_deref(),
            predecessor: self.predecessor,
            source_predecessor: self.source_predecessor,
            before_sha256: self.before.as_deref(),
            after_sha256: self.after.as_deref(),
            ambiguous: self.ambiguous,
        }
    }
}

// Size JSON without constructing a Value or serialized String for an
// oversized path/agent/operation field. The writer aborts at the byte cap.
fn bounded_json_size(record: &impl Serialize, limit: usize) -> Option<usize> {
    struct Budget(usize);
    impl io::Write for Budget {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self.0.checked_sub(bytes.len()).ok_or(io::ErrorKind::WriteZero)?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut budget = Budget(limit);
    serde_json::to_writer(&mut budget, record).ok()?;
    Some(limit - budget.0)
}

const WORD_BITS: usize = u64::BITS as usize;

#[derive(Default)]
struct Lineage {
    bits: Vec<u64>,
    count: usize,
    missing: bool,
}

impl Lineage {
    fn empty(len: usize) -> Self {
        Self {
            bits: vec![0; len.div_ceil(WORD_BITS)],
            ..Self::default()
        }
    }
    fn include(&mut self, id: usize) {
        self.bits[id / WORD_BITS] |= 1 << (id % WORD_BITS);
    }

    pub(super) fn contains(&self, id: usize) -> bool {
        self.bits
            .get(id / WORD_BITS)
            .is_some_and(|word| *word & (1 << (id % WORD_BITS)) != 0)
    }

    fn merge(&mut self, ancestor: &Self) {
        for (word, previous) in self.bits.iter_mut().zip(&ancestor.bits) {
            *word |= *previous;
        }
        self.missing |= ancestor.missing;
    }
}

struct LineageIndex<'a> {
    by_path: HashMap<&'a str, usize>,
    ancestors: Vec<Lineage>,
}

impl<'a> LineageIndex<'a> {
    pub(super) fn new(edits: &'a [Arc<Edit>]) -> Self {
        let mut by_sequence = HashMap::new();
        let mut by_path = HashMap::new();
        let mut ancestors = Vec::with_capacity(edits.len());

        // The journal is oldest first and every edge points backward. One
        // bitmap per retained record shares ancestry across every observed
        // path. The triangular bitmaps occupy at most about 264 KiB for the
        // 2,048-record journal, independent of the number of observations.
        for (id, edit) in edits.iter().enumerate() {
            let mut lineage = Lineage {
                bits: vec![0; id / WORD_BITS + 1],
                ..Lineage::default()
            };
            lineage.include(id);
            for sequence in [edit.predecessor, edit.source_predecessor].into_iter().flatten() {
                if let Some(parent) = by_sequence.get(&sequence) {
                    lineage.merge(&ancestors[*parent]);
                } else {
                    lineage.missing = true;
                }
            }
            lineage.count = lineage.bits.iter().map(|word| word.count_ones() as usize).sum();
            ancestors.push(lineage);
            by_sequence.insert(edit.sequence, id);
            // Within a path, the predecessor edge reaches every retained
            // earlier edit; FIFO eviction cannot create gaps in that chain.
            by_path.insert(edit.key.as_str(), id);
        }
        Self { by_path, ancestors }
    }
}

struct HistoryView {
    edits: Vec<Arc<Edit>>,
    unknown_since: u64,
    evicted: bool,
}

impl HistoryView {
    fn capture() -> Self {
        let history = HISTORY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Pin one coherent bounded set of immutable edits. No traversal,
        // formatting, or copying variable-length fields under the journal lock.
        Self {
            edits: history.edits.iter().cloned().collect(),
            unknown_since: history.unknown_since,
            evicted: history.evicted,
        }
    }

    fn hints<'a>(
        &self,
        index: &LineageIndex<'_>,
        observed: &'a [(PathBuf, Option<String>)],
    ) -> Vec<Hint<'a>> {
        observed.iter().map(|(path, current)| {
            let latest = key(path).and_then(|path| index.by_path.get(path.as_ref()).copied());
            let reason = match latest {
                None => Some(UnknownReason::UnrecordedChange),
                Some(id) if index.ancestors[id].missing => Some(UnknownReason::LineageEvicted),
                Some(id) if self.edits[id].ambiguous || self.edits[id].sequence <= self.unknown_since => {
                    Some(UnknownReason::AmbiguousOrUnrecordedMutation)
                }
                Some(id) if self.edits[id].after != *current => {
                    Some(UnknownReason::ObservedContentDoesNotMatchRecordedEdit)
                }
                _ => None,
            };
            Hint { path, latest, reason }
        }).collect()
    }

    fn describe(
        &self,
        index: &LineageIndex<'_>,
        hints: &[Hint<'_>],
        before_sequence: Option<u64>,
    ) -> Value {
        let mut result = json!({
            "scope": "process_local_committed_patch_history",
            "advisory_only": true,
            "exclusive_ownership": false,
            "overwrite_authority": false,
            "coherent_snapshot_verified": false,
            "history_evicted": self.evicted,
            "unrecorded_changes": "unknown",
        });
        let mut selected = Lineage::empty(self.edits.len());
        let mut selected_roots = vec![false; self.edits.len()];
        for id in hints.iter().filter_map(|hint| hint.latest) {
            if !selected_roots[id] {
                selected.merge(&index.ancestors[id]);
                selected_roots[id] = true;
            }
        }

        let mut records = BTreeMap::new();
        let mut remaining_bytes = MAX_PAGE_RECORD_BYTES;
        let mut oversized = 0usize;
        let mut oldest = None;
        let mut next = None;
        for (id, edit) in self.edits.iter().enumerate().rev() {
            let sequence = edit.sequence;
            if !selected.contains(id) || before_sequence.is_some_and(|before| sequence >= before) {
                continue;
            }
            if records.len() == MAX_PAGE_RECORDS {
                next = oldest;
                break;
            }
            let record = edit.record();
            // Charge the record JSON, its object key, colon and separator.
            let overhead = sequence.to_string().len() + 4;
            let size = bounded_json_size(&record, MAX_PAGE_RECORD_BYTES - overhead);
            if let Some(bytes) = size.map(|size| size + overhead) {
                if bytes > remaining_bytes {
                    next = oldest;
                    break;
                }
                remaining_bytes -= bytes;
                records.insert(sequence, (id, json!(record)));
            } else {
                oversized += 1;
            }
            oldest = Some(sequence);
        }
        result["hints"] = Value::Array(hints
            .iter()
            .map(|hint| {
                let mut entry = json!(hint.header(&self.edits));
                let lineage = hint.latest.map(|id| &index.ancestors[id]);
                let references: Vec<_> = records
                    .iter()
                    .filter_map(|(&sequence, (id, _))| {
                        lineage.is_some_and(|lineage| lineage.contains(*id)).then_some(sequence)
                    })
                    .collect();
                let count = lineage.map_or(0, |lineage| lineage.count);
                entry["latest_sequence"] = json!(hint.latest.map(|id| self.edits[id].sequence));
                entry["retained_lineage_count"] = json!(count);
                entry["lineage_page_contains_all_retained"] = json!(references.len() == count);
                entry["lineage_sequences"] = json!(references);
                entry
            })
            .collect());
        result["lineage_records"] = json!(records.into_iter()
            .map(|(sequence, (_, record))| (sequence, record))
            .collect::<BTreeMap<_, _>>());
        result["next_before_sequence"] = json!(next);
        result["oversized_lineage_records_skipped"] = json!(oversized);
        result
    }
}

/// Paths with retained edits by another agent, including move ancestry.
/// This is a candidate filter only. Recheck the journal after the caller
/// captures fresh bytes, without holding a journal lock across file I/O.
pub struct CompetingChanges {
    candidates: HashMap<String, u64>,
}

impl CompetingChanges {
    pub fn for_agent(agent: &str) -> Option<Self> {
        let history = HistoryView::capture();
        let mut other = Lineage::empty(history.edits.len());
        for (id, edit) in history.edits.iter().enumerate() {
            if !edit.ambiguous && edit.sequence > history.unknown_since
                && edit.agent.as_deref().is_some_and(|author| author != agent)
            {
                other.include(id);
            }
        }
        if other.bits.iter().all(|word| *word == 0) {
            return None;
        }
        let index = LineageIndex::new(&history.edits);
        let candidates = index.by_path.into_iter().filter_map(|(path, id)| {
            let latest = &history.edits[id];
            let lineage = &index.ancestors[id];
            (!latest.ambiguous && !lineage.missing
                && lineage.bits.iter().zip(&other.bits).any(|(left, right)| left & right != 0))
                .then(|| (path.to_owned(), latest.sequence))
        }).collect::<HashMap<_, _>>();
        (!candidates.is_empty()).then_some(Self { candidates })
    }

    pub fn includes(&self, path: &Path) -> bool {
        key(path).is_some_and(|path| self.candidates.contains_key(path.as_ref()))
    }

    /// Like compact_change_ownership_hints, but omit unknown, changed and
    /// unrelated records rather than enriching ordinary status with them.
    pub fn hints(&self, observed: &[(PathBuf, Option<String>)]) -> Option<Value> {
        if observed.is_empty() {
            return None;
        }
        let history = HistoryView::capture();
        let index = LineageIndex::new(&history.edits);
        let mut hints = history.hints(&index, observed);
        hints.retain(|hint| hint.reason.is_none() && hint.latest.is_some_and(|id| {
            let latest = &history.edits[id];
            self.candidates.get(&latest.key) == Some(&latest.sequence)
        }));
        (!hints.is_empty()).then(|| history.describe(&index, &hints, None))
    }
}
/// `observed` must come from a fresh authorized raw-byte capture. Equality only
/// supports a hint; it cannot detect an unrecorded rewrite to identical bytes,
/// establish exclusive ownership, or authorize an overwrite. Other processes,
/// prior process lifetimes and all unrecorded changes remain unknown.
/// Returns one bounded, deduplicated ancestry page shared across all hints.
/// Pass the returned exclusive sequence cursor with the same observations for
/// older records. A cursor does not pin the journal or make captures coherent.
pub fn compact_change_ownership_hints(
    observed: &[(PathBuf, Option<String>)],
    before_sequence: Option<u64>,
) -> Value {
    let history = HistoryView::capture();
    let index = LineageIndex::new(&history.edits);
    history.describe(&index, &history.hints(&index, observed), before_sequence)
}
