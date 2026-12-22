//! Bounded process-local history of committed edits, not ownership authority.
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{AppliedPatchDelta, AppliedPatchFileChange};

const MAX_ENDPOINTS: usize = 2048;
const MAX_PAGE_RECORDS: usize = 24;
const MAX_PAGE_RECORD_BYTES: usize = 16 * 1024;
const MAX_FULL_RESPONSE_BYTES: usize = 256 * 1024;
static HISTORY: LazyLock<Mutex<History>> = LazyLock::new(|| Mutex::new(History::default()));

#[derive(Default)]
struct History {
    sequence: u64,
    unknown_since: u64,
    evicted: bool,
    edits: VecDeque<Arc<Edit>>,
    latest: HashMap<String, Arc<Edit>>,
}

struct Edit {
    sequence: u64,
    key: String,
    path: PathBuf,
    agent: Option<String>,
    operation: Option<String>,
    before: Option<String>,
    after: Option<String>,
    predecessor: Option<u64>,
    source_predecessor: Option<u64>,
    ambiguous: bool,
}

fn key(path: &Path) -> Option<Cow<'_, str>> {
    if !path.is_absolute() {
        return None;
    }
    // Endpoint URIs are supplied by the mutation owner. No filesystem reads,
    // path reservation or permissions are acquired by this journal.
    // Do not fold case: Windows can host case-sensitive directories. Unproven
    // aliases may miss a hint, but must never borrow another path's lineage.
    let text = path.to_str()?;
    // A backslash is a literal filename byte on Unix.
    if cfg!(windows) && text.contains('\\') {
        Some(Cow::Owned(text.replace('\\', "/")))
    } else {
        Some(Cow::Borrowed(text))
    }
}

fn hash(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

struct PreparedEndpoint {
    path: PathBuf,
    before: Option<String>,
    after: Option<String>,
}

struct PreparedChange {
    endpoint: PreparedEndpoint,
    destination: Option<PreparedEndpoint>,
}

impl History {
    fn push(
        &mut self,
        endpoint: PreparedEndpoint,
        agent: Option<&str>,
        operation: Option<&str>,
        exact: bool,
        source_predecessor: Option<u64>,
    ) -> Option<u64> {
        let PreparedEndpoint {
            path,
            before,
            after,
        } = endpoint;
        let key = key(&path)?.into_owned();
        self.sequence = self.sequence.saturating_add(1);
        let previous = self.latest.get(&key);
        let predecessor = previous.map(|edit| edit.sequence);
        let ambiguous = !exact
            || agent.is_none()
            || operation.is_none()
            || previous.is_some_and(|edit| {
                edit.after != before || edit.ambiguous || edit.sequence <= self.unknown_since
            });
        if self.edits.len() == MAX_ENDPOINTS
            && let Some(evicted) = self.edits.pop_front()
        {
            if self.latest.get(&evicted.key).is_some_and(|edit| Arc::ptr_eq(edit, &evicted)) {
                self.latest.remove(&evicted.key);
            }
            self.evicted = true;
        }
        let edit = Arc::new(Edit {
            sequence: self.sequence,
            key: key.clone(),
            path,
            before,
            after,
            agent: agent.map(str::to_owned),
            operation: operation.map(str::to_owned),
            predecessor,
            source_predecessor,
            ambiguous,
        });
        self.edits.push_back(Arc::clone(&edit));
        self.latest.insert(key, edit);
        Some(self.sequence)
    }
}

/// Opaque/unrecorded mutation invalidates confidence, never deletes historical
/// lineage. The next query still requires fresh observed bytes from its caller.
pub fn invalidate_change_ownership_hints() {
    let mut history = HISTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    history.unknown_since = history.sequence;
}

/// Extend the existing committed delta with its producing call and agent. All
/// overlapping endpoint records survive (within the explicit rolling bound),
/// including overwritten rename destinations; last-writer replacement is not
/// used as a substitute for lineage.
pub fn record_change_provenance(
    agent: Option<&str>,
    operation: Option<&str>,
    delta: &AppliedPatchDelta,
) {
    delta.prepare_change_provenance()(agent, operation);
}

impl AppliedPatchDelta {
    /// Prepare digest-only edits without touching the shared history. The
    /// returned operation synchronously appends the whole delta in commit order.
    pub fn prepare_change_provenance(&self) -> impl FnOnce(Option<&str>, Option<&str>) + use<> {
        let exact = self.is_exact();
        let changes = self
            .changes()
            .iter()
            .map(|change| {
                let after_hash = |text: &str| {
                    change.write_receipt
                        .as_ref()
                        .map_or_else(|| hash(text), |receipt| receipt.sha256.clone())
                };
                let path = self.endpoint_path(&change.path);
                let (before, after, destination) = match &change.change {
                    AppliedPatchFileChange::Add {
                        content,
                        overwritten_content,
                    } => (
                        overwritten_content.as_deref().map(hash),
                        Some(after_hash(content)),
                        None,
                    ),
                    AppliedPatchFileChange::Delete { content } => (Some(hash(content)), None, None),
                    AppliedPatchFileChange::Update {
                        old_content,
                        new_content,
                        move_path,
                        overwritten_move_content,
                    } => {
                        let before = Some(hash(old_content));
                        let after = Some(after_hash(new_content));
                        if let Some(path) = move_path {
                            let destination = PreparedEndpoint {
                                path: self.endpoint_path(path),
                                before: overwritten_move_content.as_deref().map(hash),
                                after,
                            };
                            (before, None, Some(destination))
                        } else {
                            (before, after, None)
                        }
                    }
                };
                PreparedChange {
                    endpoint: PreparedEndpoint {
                        path,
                        before,
                        after,
                    },
                    destination,
                }
            })
            .collect::<Vec<_>>();
        move |agent, operation| {
            let mut history = HISTORY
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !exact {
                history.unknown_since = history.sequence;
            }
            for PreparedChange {
                endpoint,
                destination,
            } in changes
            {
                let source_sequence =
                    history.push(endpoint, agent, operation, exact, /*source_predecessor*/ None);
                if let Some(destination) = destination {
                    history.push(destination, agent, operation, exact, source_sequence);
                }
            }
        }
    }
}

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
    fn include(&mut self, id: usize) {
        self.bits[id / WORD_BITS] |= 1 << (id % WORD_BITS);
    }

    fn contains(&self, id: usize) -> bool {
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
    fn new(edits: &'a [Arc<Edit>]) -> Self {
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

enum LineageView {
    Full,
    Page { before_sequence: Option<u64> },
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

    fn describe(
        &self,
        observed: &[(PathBuf, Option<String>)],
        lineage_view: LineageView,
    ) -> Value {
        let index = LineageIndex::new(&self.edits);
        let hints = observed.iter().map(|(path, current)| {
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
        });

        let mut result = json!({
            "scope": "process_local_committed_patch_history",
            "advisory_only": true,
            "exclusive_ownership": false,
            "overwrite_authority": false,
            "coherent_snapshot_verified": false,
            "history_evicted": self.evicted,
            "unrecorded_changes": "unknown",
        });
        if let LineageView::Page { before_sequence } = lineage_view {
            let hints: Vec<_> = hints.collect();
            let mut selected = Lineage {
                bits: vec![0; self.edits.len().div_ceil(WORD_BITS)],
                ..Lineage::default()
            };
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
        } else {
            // Preserve the legacy inline shape for ordinary results, but
            // charge headers and repeated records against one response cap.
            // Reserve enough for the envelope, including the omission count.
            let mut remaining = MAX_FULL_RESPONSE_BYTES - 1024;
            let mut headers = Vec::new();
            let mut record_sizes = vec![None; self.edits.len()];
            const HEADER_OVERHEAD: usize = ",\"lineage\":[],\"lineage_truncated\":true,".len();
            for hint in hints {
                let header = hint.header(&self.edits);
                let Some(limit) = remaining.checked_sub(HEADER_OVERHEAD) else {
                    break;
                };
                let Some(header_size) = bounded_json_size(&header, limit) else {
                    break;
                };
                remaining -= header_size + HEADER_OVERHEAD;

                let mut records = Vec::new();
                if let Some(lineage) = hint.latest.map(|id| &index.ancestors[id]) {
                    for (word_index, &bits) in lineage.bits.iter().enumerate().rev() {
                        let mut word = bits;
                        while word != 0 {
                            let bit = WORD_BITS - 1 - word.leading_zeros() as usize;
                            let id = word_index * WORD_BITS + bit;
                            let record = self.edits[id].record();
                            let size = *record_sizes[id].get_or_insert_with(|| {
                                bounded_json_size(&record, MAX_FULL_RESPONSE_BYTES)
                            });
                            let Some(bytes) = size.map(|size| size + 1).filter(|&bytes| bytes <= remaining) else {
                                break;
                            };
                            remaining -= bytes;
                            records.push(json!(record));
                            word &= !(1 << bit);
                        }
                        if word != 0 {
                            break;
                        }
                    }
                    // Return the freshest retained ancestry under the limit;
                    // present the chosen records in their original order.
                    records.reverse();
                }
                let mut entry = json!(header);
                if hint.latest.is_some_and(|id| records.len() < index.ancestors[id].count) {
                    entry["lineage_truncated"] = json!(true);
                }
                entry["lineage"] = Value::Array(records);
                headers.push(entry);
            }
            if headers.len() < observed.len() {
                result["omitted_hints"] = json!(observed.len() - headers.len());
            }
            result["hints"] = Value::Array(headers);
        }
        result
    }
}

/// `observed` must come from a fresh authorized raw-byte capture. Equality only
/// supports a hint; it cannot detect an unrecorded rewrite to identical bytes,
/// establish exclusive ownership, or authorize an overwrite. Other processes,
/// prior process lifetimes and all unrecorded changes remain unknown.
/// The full view keeps inline lineage for compatibility. If the response
/// budget is exceeded, an incomplete lineage reports `lineage_truncated`;
/// unreturned trailing hints are counted in `omitted_hints`. Use the compact
/// view to page retained ancestry beyond the inline limit.
pub fn change_ownership_hints(observed: &[(PathBuf, Option<String>)]) -> Value {
    HistoryView::capture().describe(observed, LineageView::Full)
}

/// Use the same attribution as the full view, with one bounded, deduplicated
/// ancestry page shared across all hints. Pass the returned exclusive sequence
/// cursor with the same observations for older records. A cursor does not pin
/// the in-memory journal or make successive captures coherent.
pub fn compact_change_ownership_hints(
    observed: &[(PathBuf, Option<String>)],
    before_sequence: Option<u64>,
) -> Value {
    HistoryView::capture().describe(observed, LineageView::Page { before_sequence })
}
