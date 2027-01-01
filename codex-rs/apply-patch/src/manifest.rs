//! Operation-bound endpoint outcomes. Never reconstructed from Git or later reads.
use crate::AppliedPatchWriteReceipt;
use crate::ApplyPatchError;
use crate::Hunk;
use codex_exec_server::FileMutationOutcome;
use codex_utils_path_uri::PathUri;
use serde::Serialize;
use sha2::Digest;
use std::collections::{BTreeMap, BTreeSet, HashSet};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PatchByteIdentity {
    Unknown,
    Absent,
    Present {
        sha256: String,
        bytes: Option<usize>,
    },
}

impl PatchByteIdentity {
    fn from_receipt(receipt: Option<&AppliedPatchWriteReceipt>) -> Self {
        receipt.map_or(Self::Absent, |receipt| Self::Present {
            sha256: receipt.sha256.clone(),
            bytes: Some(receipt.bytes),
        })
    }

    /// Length is useful receipt metadata, but rejected attempts can know only
    /// the hash. Unknown endpoints never establish equality.
    fn same_bytes(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Absent, Self::Absent) => true,
            (Self::Present { sha256: left, .. }, Self::Present { sha256: right, .. }) => {
                left == right
            }
            _ => false,
        }
    }

    fn from_content(content: Option<&str>) -> Self {
        content.map_or(Self::Absent, |content| Self::Present {
            sha256: hex::encode(sha2::Sha256::digest(content.as_bytes())),
            bytes: Some(content.len()),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchFileOutcome {
    Committed,
    Unchanged,
    Failed,
    Unattempted,
    Uncertain,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchManifestOperation {
    Add,
    Delete,
    Update,
    Move,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchManifestRole {
    Source,
    Destination,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PatchManifestEntry {
    pub path: String,
    pub operation: PatchManifestOperation,
    pub hunk_ordinal: usize,
    pub hunk_ordinals: Vec<usize>,
    pub operations: Vec<PatchManifestOperation>,
    /// Moves have separate source and destination receipts, including partial moves.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<PatchManifestRole>,
    pub before: PatchByteIdentity,
    pub after: PatchByteIdentity,
    pub outcome: PatchFileOutcome,
    pub rolled_back: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cleanup_required: Vec<PatchCleanupRequired>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PatchCleanupRequired {
    pub retained_path: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq)]
struct ManifestTarget {
    receipt: PatchManifestEntry,
    endpoint: Option<String>,
}

impl ManifestTarget {
    fn key(&self) -> &str {
        self.endpoint.as_deref().unwrap_or(&self.receipt.path)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct RollbackTargets {
    committed: BTreeSet<usize>,
    uncertain: BTreeSet<usize>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct PatchManifest {
    entries: Vec<ManifestTarget>,
    hunk_offsets: Vec<usize>,
    active_hunk: Option<usize>,
    rollback: Option<BTreeMap<String, RollbackTargets>>,
    final_identities: BTreeMap<String, PatchByteIdentity>,
}

impl PatchManifest {
    pub(crate) fn cleanup(&self) -> impl Iterator<Item = &PatchCleanupRequired> {
        self.entries.iter().flat_map(|entry| &entry.receipt.cleanup_required)
    }

    pub fn new(hunks: &[Hunk], cwd: &PathUri) -> Self {
        let mut entries = Vec::new();
        let mut hunk_offsets = vec![0];
        for (index, hunk) in hunks.iter().enumerate() {
            let source = hunk.resolve_path(cwd).map_or_else(
                |_| hunk.source_path().display().to_string(),
                |path| path.to_string(),
            );
            let (operation, destination) = match hunk {
                Hunk::AddFile { .. } => (PatchManifestOperation::Add, None),
                Hunk::DeleteFile { .. } => (PatchManifestOperation::Delete, None),
                Hunk::UpdateFile {
                    move_path: Some(path),
                    ..
                } => (PatchManifestOperation::Move, Some(path)),
                Hunk::UpdateFile { .. } => (PatchManifestOperation::Update, None),
            };
            let entry = |path, role| ManifestTarget {
                receipt: PatchManifestEntry {
                    path,
                    operation,
                    role,
                    hunk_ordinal: index + 1,
                    hunk_ordinals: vec![index + 1],
                    operations: vec![operation],
                    before: PatchByteIdentity::Unknown,
                    after: PatchByteIdentity::Unknown,
                    outcome: PatchFileOutcome::Unattempted,
                    rolled_back: false,
                    cleanup_required: Vec::new(),
                },
                endpoint: None,
            };
            // Publication order, not the order of paths in a map.
            if let Some(destination) = destination {
                let path = cwd.join(&destination.to_string_lossy()).map_or_else(
                    |_| destination.display().to_string(),
                    |path| path.to_string(),
                );
                entries.push(entry(path, Some(PatchManifestRole::Destination)));
            }
            entries.push(entry(source, destination.map(|_| PatchManifestRole::Source)));
            hunk_offsets.push(entries.len());
        }
        Self {
            entries,
            hunk_offsets,
            ..Self::default()
        }
    }

    pub fn append(&mut self, other: Self) {
        // Appended manifests are already settled; only the original plan can
        // have active hunks. Do not reinterpret attempt-local ordinal numbers.
        self.entries.extend(other.entries);
        self.final_identities.extend(other.final_identities);
    }

    fn hunk_range(&self, index: usize) -> std::ops::Range<usize> {
        match (self.hunk_offsets.get(index), self.hunk_offsets.get(index + 1)) {
            (Some(&start), Some(&end)) => start..end,
            _ => 0..0,
        }
    }

    pub fn begin_hunk(&mut self, index: usize) {
        self.active_hunk = Some(index);
    }

    pub fn finish_hunk(&mut self) {
        self.active_hunk = None;
    }

    /// Bind the active receipt to continuity captured by the mutation owner.
    /// Requested paths still select receipts and label output, not authority.
    pub fn bind_endpoint(&mut self, path: &PathUri, identity: &str) {
        if let Some(index) = self.active_target(&path.to_string()) {
            self.entries[index].endpoint = Some(identity.to_owned());
        }
    }

    pub fn begin_rollback(&mut self) {
        self.rollback = Some(BTreeMap::new());
        for index in 0..self.entries.len() {
            self.refresh_rollback_target(index);
        }
    }

    pub fn finish_rollback(&mut self) {
        self.rollback = None;
    }

    fn refresh_rollback_target(&mut self, index: usize) {
        let Some(rollback) = &mut self.rollback else {
            return;
        };
        let entry = &self.entries[index].receipt;
        if let Some(targets) = rollback.get_mut(&entry.path) {
            targets.committed.remove(&index);
            targets.uncertain.remove(&index);
        }
        if entry.rolled_back {
            return;
        }
        match entry.outcome {
            PatchFileOutcome::Committed => {
                rollback.entry(entry.path.clone()).or_default().committed.insert(index);
            }
            PatchFileOutcome::Uncertain => {
                rollback.entry(entry.path.clone()).or_default().uncertain.insert(index);
            }
            _ => {}
        }
    }

    pub fn snapshot(&self) -> Vec<PatchManifestEntry> {
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        enum EndpointKey<'a> {
            KnownOrRequested(&'a str),
            AmbiguousRequested(&'a str),
        }

        struct EndpointState<'a> {
            before: &'a PatchByteIdentity,
            after: &'a PatchByteIdentity,
            outcome: PatchFileOutcome,
            affected_or_uncertain: bool,
        }

        // Rejected/unattempted entries can lack an endpoint capture. Associate
        // them with known attempts of the same requested spelling only when
        // that spelling has never had conflicting captured identities.
        let mut known = BTreeMap::new();
        for target in &self.entries {
            if let Some(endpoint) = target.endpoint.as_deref() {
                known
                    .entry(target.receipt.path.as_str())
                    .and_modify(|identity: &mut Option<&str>| {
                        if *identity != Some(endpoint) {
                            *identity = None;
                        }
                    })
                    .or_insert(Some(endpoint));
            }
        }

        let mut states = BTreeMap::<EndpointKey<'_>, EndpointState<'_>>::new();
        let mut indices = BTreeMap::<(&str, EndpointKey<'_>), usize>::new();
        let mut ordinals = HashSet::new();
        let mut files = Vec::<(EndpointKey<'_>, PatchManifestEntry)>::new();
        for target in &self.entries {
            let entry = &target.receipt;
            let path = entry.path.as_str();
            let key = match (target.endpoint.as_deref(), known.get(path).copied()) {
                (Some(endpoint), _) | (None, Some(Some(endpoint))) => {
                    EndpointKey::KnownOrRequested(endpoint)
                }
                (None, Some(None)) => EndpointKey::AmbiguousRequested(path),
                (None, None) => EndpointKey::KnownOrRequested(path),
            };
            let state = states.entry(key).or_insert(EndpointState {
                before: &entry.before,
                after: &entry.after,
                outcome: entry.outcome,
                affected_or_uncertain: false,
            });
            if state.outcome == PatchFileOutcome::Unattempted {
                state.before = &entry.before;
            }
            // Keep failures/uncertainty until a later actual receipt supplies
            // a final identity; an unreached suffix supplies no identity.
            if entry.outcome != PatchFileOutcome::Unattempted {
                state.after = &entry.after;
                state.outcome = entry.outcome;
            }
            state.affected_or_uncertain |= matches!(
                entry.outcome,
                PatchFileOutcome::Committed | PatchFileOutcome::Uncertain
            );

            // Keep requested spellings and their individual hunk attribution,
            // while every spelling of a proven endpoint reports its final state.
            let index = *indices.entry((path, key)).or_insert_with(|| {
                let index = files.len();
                let mut file = entry.clone();
                file.cleanup_required.clear();
                files.push((key, file));
                ordinals.insert((index, entry.hunk_ordinal));
                index
            });
            let file = &mut files[index].1;
            if ordinals.insert((index, entry.hunk_ordinal)) {
                file.hunk_ordinals.push(entry.hunk_ordinal);
            }
            if !file.operations.contains(&entry.operation) {
                file.operations.push(entry.operation);
            }
            file.operation = entry.operation;
            file.role = entry.role;
            file.rolled_back |= entry.rolled_back;
            file.cleanup_required.extend(entry.cleanup_required.iter().cloned());
        }
        files
            .into_iter()
            .map(|(key, mut file)| {
                let state = &states[&key];
                let final_identity = match key {
                    EndpointKey::KnownOrRequested(key) => self.final_identities.get(key),
                    EndpointKey::AmbiguousRequested(_) => None,
                };
                let after = final_identity.unwrap_or(state.after);
                let same_bytes = state.before.same_bytes(after);
                file.before = state.before.clone();
                file.after = after.clone();
                file.outcome = if final_identity.is_none() {
                    state.outcome
                } else if *after == PatchByteIdentity::Unknown {
                    if state.affected_or_uncertain {
                        PatchFileOutcome::Uncertain
                    } else {
                        PatchFileOutcome::Failed
                    }
                } else if !same_bytes {
                    PatchFileOutcome::Committed
                } else if state.outcome == PatchFileOutcome::Failed {
                    PatchFileOutcome::Failed
                } else {
                    PatchFileOutcome::Unchanged
                };
                file.rolled_back &= same_bytes;
                file
            })
            .collect()
    }

    /// Publication order puts a move's destination first and source last.
    fn reject_preflight(&mut self, endpoint: &crate::PreflightEndpointFailure) {
        let mut range = self.hunk_range(endpoint.hunk_index);
        let target = if endpoint.destination { range.next() } else { range.next_back() };
        if let Some(target) = target {
            let entry = &mut self.entries[target].receipt;
            entry.outcome = PatchFileOutcome::Failed;
            if let Some(identity) = &endpoint.observed {
                entry.before = identity.clone();
                entry.after = identity.clone();
            }
        }
    }

    pub fn reject(&mut self, error: &ApplyPatchError) {
        if let ApplyPatchError::PreflightRejected { error, rejected, .. } = error {
            self.reject(error);
            for endpoint in rejected {
                self.reject_preflight(endpoint);
            }
            return;
        }
        for mismatch in error.context_mismatches() {
            let Some(index) = mismatch.hunk_ordinal.checked_sub(1) else {
                continue;
            };
            let range = self.hunk_range(index);
            for target in &mut self.entries[range] {
                let entry = &mut target.receipt;
                if entry.path == mismatch.canonical_path {
                    entry.outcome = PatchFileOutcome::Failed;
                    // Chained preflight hashes describe in-memory results, not file bytes.
                    if mismatch.edits_result_of_hunk.is_none() {
                        entry.before = PatchByteIdentity::Present {
                            sha256: mismatch.current_content_sha256.clone(),
                            bytes: None,
                        };
                        entry.after = entry.before.clone();
                    }
                }
            }
        }
        if let Some(index) = self.active_hunk {
            let range = self.hunk_range(index);
            let targets = &mut self.entries[range];
            if !targets.iter().any(|target| {
                matches!(
                    target.receipt.outcome,
                    PatchFileOutcome::Failed | PatchFileOutcome::Uncertain
                )
            }) && let Some(target) = targets.iter_mut().find(|target| {
                target.receipt.outcome == PatchFileOutcome::Unattempted
            }) {
                target.receipt.outcome = PatchFileOutcome::Failed;
            }
        }
    }

    fn active_target(&self, path: &str) -> Option<usize> {
        self.hunk_range(self.active_hunk?)
            .rev()
            .find(|&index| self.entries[index].receipt.path == path)
    }

    fn target(&self, path: &str, reconcile_uncertain: bool) -> Option<usize> {
        if let Some(rollback) = &self.rollback {
            let targets = rollback.get(path)?;
            if reconcile_uncertain {
                targets.uncertain.last().copied()
            } else {
                targets.committed.last().copied()
            }
        } else {
            self.active_target(path)
        }
    }

    pub fn record_discard_failure(&mut self, path: &PathUri, ordinal: usize, cleanup: PatchCleanupRequired) {
        // Retained objects follow publication order per requested spelling. Only
        // in-place updates can repeat, and unchanged hunks retain no object.
        let path = path.to_string();
        if let Some(entry) = self.entries.iter_mut()
            .map(|target| &mut target.receipt)
            .filter(|entry| entry.path == path && entry.outcome == PatchFileOutcome::Committed)
            .nth(ordinal)
        {
            entry.cleanup_required.push(cleanup);
        }
    }

    pub fn record_rollback_custody(
        &mut self,
        path: &PathUri,
        retained: impl Iterator<Item = PatchCleanupRequired>,
    ) {
        let path = path.to_string();
        let target = self.rollback.as_ref()
            .and_then(|rollback| rollback.get(&path))
            .and_then(|targets| targets.committed.last().into_iter().chain(targets.uncertain.last()).max())
            .copied();
        let Some(target) = target else {
            return;
        };
        let cleanup = &mut self.entries[target].receipt.cleanup_required;
        let known_paths = cleanup.iter().map(|entry| entry.retained_path.as_str()).collect::<HashSet<_>>();
        let newly_reported = retained.filter(|entry| !known_paths.contains(entry.retained_path.as_str())).collect::<Vec<_>>();
        cleanup.extend(newly_reported);
    }

    pub fn uncertain(&mut self, path: &PathUri) {
        let mut key = path.to_string();
        if let Some(index) = self.target(&key, /*reconcile_uncertain*/ false) {
            let target = &mut self.entries[index];
            target.receipt.outcome = PatchFileOutcome::Uncertain;
            target.receipt.after = PatchByteIdentity::Unknown;
            key = target.key().to_owned();
            self.refresh_rollback_target(index);
        }
        self.final_identities.insert(key, PatchByteIdentity::Unknown);
    }

    /// Reuse the mutation owner's existing failure reconciliation, not a later
    /// Git inventory. A failed rollback can leave a known committed prefix.
    pub fn confirm_no_write(&mut self, path: &PathUri, expected: Option<&str>) {
        let mut key = path.to_string();
        let identity = PatchByteIdentity::from_content(expected);
        let rolling_back = self.rollback.is_some();
        if let Some(index) = self.target(&key, /*reconcile_uncertain*/ true) {
            let target = &mut self.entries[index];
            let entry = &mut target.receipt;
            entry.after = identity.clone();
            if rolling_back {
                entry.outcome = PatchFileOutcome::Committed;
            } else {
                entry.before = identity.clone();
                entry.outcome = PatchFileOutcome::Failed;
            }
            key = target.key().to_owned();
            self.refresh_rollback_target(index);
        }
        self.final_identities.insert(key, identity);
    }

    pub fn record(
        &mut self,
        path: &PathUri,
        expected: Option<&str>,
        replacement: Option<&AppliedPatchWriteReceipt>,
        outcome: &FileMutationOutcome,
    ) {
        let rolling_back = self.rollback.is_some();
        let Some(index) = self.target(&path.to_string(), /*reconcile_uncertain*/ false) else {
            return;
        };
        let target = &mut self.entries[index];
        let entry = &mut target.receipt;
        match outcome {
            FileMutationOutcome::CommittedCleanupRequired { retained_path, message }
            | FileMutationOutcome::RecoveryRequired { retained_path, message } => {
                entry.cleanup_required.push(PatchCleanupRequired {
                    retained_path: retained_path.display().to_string(),
                    message: message.clone(),
                });
            }
            _ => {}
        }
        match outcome {
            FileMutationOutcome::Committed
            | FileMutationOutcome::CommittedObject { .. }
            | FileMutationOutcome::CommittedCleanupRequired { .. }
            | FileMutationOutcome::CommittedRetained { .. }
            | FileMutationOutcome::Unchanged => {
                // Only a successful conditional receipt validates the expected bytes.
                if !rolling_back {
                    entry.before = PatchByteIdentity::from_content(expected);
                }
                entry.after = PatchByteIdentity::from_receipt(replacement);
                entry.outcome = if (rolling_back && entry.before.same_bytes(&entry.after))
                    || matches!(outcome, FileMutationOutcome::Unchanged)
                {
                    PatchFileOutcome::Unchanged
                } else {
                    PatchFileOutcome::Committed
                };
                entry.rolled_back |= rolling_back;
            }
            FileMutationOutcome::Conflict => {
                entry.outcome = if rolling_back {
                    PatchFileOutcome::Uncertain
                } else {
                    PatchFileOutcome::Failed
                };
                entry.after = PatchByteIdentity::Unknown;
            }
            FileMutationOutcome::RecoveryRequired { .. } => {
                entry.outcome = PatchFileOutcome::Uncertain;
                entry.after = PatchByteIdentity::Unknown;
            }
        }
        let after = entry.after.clone();
        self.final_identities.insert(target.key().to_owned(), after);
        self.refresh_rollback_target(index);
    }
}
