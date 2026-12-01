//! Bounded process-local history of committed edits, not ownership authority.
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{AppliedPatchDelta, AppliedPatchFileChange};

const MAX_ENDPOINTS: usize = 2048;
const MAX_PAGE_RECORDS: usize = 24;
const MAX_PAGE_RECORD_BYTES: usize = 16 * 1024;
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

struct Hint<'a> {
    path: &'a Path,
    latest: Option<&'a Edit>,
    reason: Option<&'static str>,
    lineage: BTreeSet<u64>,
}

impl Hint<'_> {
    fn header(&self) -> Value {
        let attributable = self.latest.filter(|_| self.reason.is_none());
        json!({
            "path": self.path,
            "status": if self.reason.is_some() { "unknown" } else { "recorded_hint" },
            "unknown_reason": self.reason,
            "producing_agent": attributable.and_then(|edit| edit.agent.as_deref()),
            "producing_operation": attributable.and_then(|edit| edit.operation.as_deref()),
        })
    }
}

impl Edit {
    fn describe(&self) -> Value {
        json!({
            "sequence": self.sequence,
            "path": self.path,
            "agent_id": self.agent,
            "operation_id": self.operation,
            "predecessor": self.predecessor,
            "source_predecessor": self.source_predecessor,
            "before_sha256": self.before,
            "after_sha256": self.after,
            "ambiguous": self.ambiguous,
        })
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
        let mut paths: HashMap<&str, Vec<u64>> = HashMap::new();
        let mut edits = HashMap::new();
        for edit in &self.edits {
            paths.entry(&edit.key).or_default().push(edit.sequence);
            edits.insert(edit.sequence, edit.as_ref());
        }
        let hints: Vec<_> = observed
            .iter()
            .map(|(path, current)| {
                let direct = key(path).and_then(|path| paths.get(path.as_ref()));
                let latest = direct.and_then(|sequences| sequences.last()).map(|id| edits[id]);
                let mut pending = direct.cloned().unwrap_or_default();
                let mut lineage = BTreeSet::new();
                let mut missing_ancestor = false;
                while let Some(id) = pending.pop() {
                    let Some(edit) = edits.get(&id) else {
                        missing_ancestor = true;
                        continue;
                    };
                    if lineage.insert(id) {
                        // Retain overwritten-destination and rename-source history.
                        pending.extend([edit.predecessor, edit.source_predecessor].into_iter().flatten());
                    }
                }
                let reason = match latest {
                    None => Some("unrecorded_change"),
                    Some(_) if missing_ancestor => Some("lineage_evicted"),
                    Some(edit) if edit.ambiguous || edit.sequence <= self.unknown_since => {
                        Some("ambiguous_or_unrecorded_mutation")
                    }
                    Some(edit) if edit.after != *current => {
                        Some("observed_content_does_not_match_recorded_edit")
                    }
                    _ => None,
                };
                Hint { path, latest, reason, lineage }
            })
            .collect();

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
            let selected = hints
                .iter()
                .flat_map(|hint| hint.lineage.iter().copied())
                .filter(|id| before_sequence.is_none_or(|before| *id < before))
                .collect::<BTreeSet<_>>();
            let mut records = BTreeMap::new();
            let mut remaining_bytes = MAX_PAGE_RECORD_BYTES;
            let mut oversized = 0usize;
            let mut oldest = None;
            let mut next = None;
            for id in selected.into_iter().rev() {
                if records.len() == MAX_PAGE_RECORDS {
                    next = oldest;
                    break;
                }
                let record = edits[&id].describe();
                // Charge the record JSON, its object key, colon and separator.
                let bytes = record.to_string().len().saturating_add(id.to_string().len() + 4);
                if bytes > MAX_PAGE_RECORD_BYTES {
                    oversized += 1;
                } else if bytes > remaining_bytes {
                    next = oldest;
                    break;
                } else {
                    remaining_bytes -= bytes;
                    records.insert(id, record);
                }
                oldest = Some(id);
            }
            result["hints"] = json!(hints
                .iter()
                .map(|hint| {
                    let mut entry = hint.header();
                    let references: Vec<_> = records
                        .keys()
                        .copied()
                        .filter(|id| hint.lineage.contains(id))
                        .collect();
                    entry["latest_sequence"] = json!(hint.latest.map(|edit| edit.sequence));
                    entry["retained_lineage_count"] = json!(hint.lineage.len());
                    entry["lineage_page_contains_all_retained"] = json!(references.len() == hint.lineage.len());
                    entry["lineage_sequences"] = json!(references);
                    entry
                })
                .collect::<Vec<_>>());
            result["lineage_records"] = json!(records);
            result["next_before_sequence"] = json!(next);
            result["oversized_lineage_records_skipped"] = json!(oversized);
        } else {
            result["hints"] = json!(hints
                .iter()
                .map(|hint| {
                    let mut entry = hint.header();
                    entry["lineage"] = json!(hint
                        .lineage
                        .iter()
                        .map(|id| edits[id].describe())
                        .collect::<Vec<_>>());
                    entry
                })
                .collect::<Vec<_>>());
        }
        result
    }
}

/// `observed` must come from a fresh authorized raw-byte capture. Equality only
/// supports a hint; it cannot detect an unrecorded rewrite to identical bytes,
/// establish exclusive ownership, or authorize an overwrite. Other processes,
/// prior process lifetimes and all unrecorded changes remain unknown.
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
