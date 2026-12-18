//! Generation-bound retention indexes, tokens and mutation publication.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use crate::{
    MAX_RAW_OUTPUT_ARTIFACT_BYTES, MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD,
    MAX_RETAINED_ARTIFACT_BYTES_TOTAL, MAX_RETENTION_INDEX_ROOTS, RetentionRegistry,
    lock_retention_registry, run_blocking_artifact_io,
};

const RETENTION_BYTE_GUARD_BAND: u64 = MAX_RAW_OUTPUT_ARTIFACT_BYTES as u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetentionModeKind {
    Indexed,
    Dirty,
    Reconciling,
    ScanOnly,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RetentionDeltaDisposition {
    ApplyIndexed,
    IgnoreScanOnly,
    RejectCurrent,
    RejectStale,
}

#[derive(Debug, Clone)]
pub(super) struct ArtifactRetentionRecord {
    pub(super) path: PathBuf,
    pub(super) thread_directory: PathBuf,
    pub(super) bytes: u64,
    pub(super) modified: SystemTime,
    pub(super) protected: bool,
}

#[derive(Debug, Clone, Default)]
pub(super) struct ThreadRetentionIndex {
    artifacts: usize,
    pub(super) unprotected_paths: BTreeSet<PathBuf>,
    bytes: u64,
    pub(super) unprotected_bytes: u64,
    pub(super) unprotected: usize,
}

impl ThreadRetentionIndex {
    fn is_near_limit(&self) -> bool {
        self.unprotected >= max_retained_artifacts_per_thread().saturating_sub(1)
            || self.unprotected_bytes >= MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD
                .saturating_sub(RETENTION_BYTE_GUARD_BAND)
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct RetentionIndex {
    pub(super) records: BTreeMap<PathBuf, ArtifactRetentionRecord>,
    pub(super) threads: BTreeMap<PathBuf, ThreadRetentionIndex>,
    pub(super) global_order: BTreeSet<(SystemTime, PathBuf)>,
    pub(super) total_bytes: u64,
    pub(super) unprotected_bytes: u64,
    pub(super) unprotected: usize,
    pub(super) near_limit_threads: usize,
    pub(super) logical_mutations_since_reconciliation: u64,
    pub(super) near_limit_reconciled: bool,
    pub(super) near_limit_pending: bool,
    pub(super) background_reconciliation_pending: bool,
}

impl RetentionIndex {
    // Callers normalize keys before taking the registry mutex. Index operations
    // must not resolve filesystem paths while that shared mutex is held.
    pub(super) fn insert(&mut self, record: ArtifactRetentionRecord) -> bool {
        self.remove(&record.path);
        // Protected history is never evicted and charges no budget, so it is not
        // indexed: its growth must not exhaust the bounded index and push every
        // commit into full-root scans. Clearing a marker publishes the record again.
        if record.protected {
            return true;
        }
        let Some(thread_bytes) = self
            .threads
            .get(&record.thread_directory)
            .map_or(Some(record.bytes), |thread| {
                thread.bytes.checked_add(record.bytes)
            })
        else {
            return false;
        };
        let Some(total_bytes) = self.total_bytes.checked_add(record.bytes) else {
            return false;
        };
        let thread = self
            .threads
            .entry(record.thread_directory.clone())
            .or_default();
        let was_near = thread.is_near_limit();
        thread.artifacts = thread.artifacts.saturating_add(1);
        thread.bytes = thread_bytes;
        if !record.protected {
            thread.unprotected_paths.insert(record.path.clone());
            thread.unprotected_bytes += record.bytes;
            thread.unprotected = thread.unprotected.saturating_add(1);
            self.unprotected = self.unprotected.saturating_add(1);
            // Bounded by the checked total_bytes above.
            self.unprotected_bytes += record.bytes;
        }
        self.near_limit_threads += usize::from(!was_near && thread.is_near_limit());
        self.total_bytes = total_bytes;
        if !record.protected {
            self.global_order.insert((record.modified, record.path.clone()));
        }
        self.records.insert(record.path.clone(), record);
        true
    }

    pub(super) fn remove(&mut self, path: &Path) -> Option<ArtifactRetentionRecord> {
        let record = self.records.remove(path)?;
        self.global_order
            .remove(&(record.modified, record.path.clone()));
        self.total_bytes = self.total_bytes.saturating_sub(record.bytes);
        if !record.protected {
            self.unprotected = self.unprotected.saturating_sub(1);
            self.unprotected_bytes = self.unprotected_bytes.saturating_sub(record.bytes);
        }
        let remove_thread = if let Some(thread) = self.threads.get_mut(&record.thread_directory) {
            let was_near = thread.is_near_limit();
            thread.artifacts = thread.artifacts.saturating_sub(1);
            thread.unprotected_paths.remove(path);
            thread.bytes = thread.bytes.saturating_sub(record.bytes);
            if !record.protected {
                thread.unprotected_bytes = thread.unprotected_bytes.saturating_sub(record.bytes);
                thread.unprotected = thread.unprotected.saturating_sub(1);
            }
            self.near_limit_threads -= usize::from(was_near && !thread.is_near_limit());
            thread.artifacts == 0
        } else {
            false
        };
        if remove_thread {
            self.threads.remove(&record.thread_directory);
        }
        Some(record)
    }

    pub(super) fn thread_cache_totals(&self, directory: &Path) -> (u64, usize) {
        self.threads.get(directory).map_or((0, 0), |thread| {
            (thread.unprotected_bytes, thread.unprotected)
        })
    }

    pub(super) fn is_near_limit(&self) -> bool {
        let global_near = self.unprotected >= max_retained_artifacts_total().saturating_sub(1)
            || self.unprotected_bytes
                >= MAX_RETAINED_ARTIFACT_BYTES_TOTAL.saturating_sub(RETENTION_BYTE_GUARD_BAND);
        global_near || self.near_limit_threads != 0
    }

    fn note_logical_mutation(&mut self) {
        self.logical_mutations_since_reconciliation = self
            .logical_mutations_since_reconciliation
            .saturating_add(1);
    }
}

#[derive(Debug)]
pub(super) enum RetentionRootMode {
    Indexed(RetentionIndex),
    Dirty,
    Reconciling { invalidated: bool },
    ScanOnly { operations_since_probe: u64 },
}

#[derive(Debug)]
pub(super) struct RetentionRootState {
    pub(super) generation: u64,
    pub(super) mode: RetentionRootMode,
    pub(super) last_access: u64,
    /// When this process last scheduled a rescan for other processes' writes.
    /// Kept outside the index, which each rescan replaces.
    pub(super) last_external_reconciliation: Option<std::time::Instant>,
    /// When a commit last handed a forced or near-limit rescan of a usable
    /// index to the background refresh instead of running it inline.
    pub(super) last_deferred_reconciliation: Option<std::time::Instant>,
    /// Index rebuilds handed to the background refresh that have not finished.
    /// At the bound the next rebuild runs inline, so a root that keeps being
    /// invalidated, or cannot be indexed, still gets a complete scan.
    pub(super) unfinished_deferred_rebuilds: u8,
}

#[derive(Debug, Clone)]
pub(super) struct RetentionIndexToken {
    pub(super) root: PathBuf,
    pub(super) generation: Option<u64>,
    pub(super) starting_mode: RetentionModeKind,
}

pub(crate) fn max_retained_artifacts_per_thread() -> usize {
    128
}

/// The 2 GiB byte limit bounds disk use; at the ~195 KiB mean unprotected
/// artifact this count binds near 1.5 GiB. At 1,024 a shared root sat at the
/// count limit, so every commit evicted and near-limit rescans recurred.
pub(super) fn max_retained_artifacts_total() -> usize {
    8_192
}

pub(super) fn indexing_disabled() -> &'static AtomicBool {
    static DISABLED: AtomicBool = AtomicBool::new(false);
    &DISABLED
}

pub(super) fn next_index_generation() -> Option<u64> {
    static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
    if indexing_disabled().load(Ordering::Acquire) {
        return None;
    }
    match NEXT_GENERATION.try_update(Ordering::AcqRel, Ordering::Acquire, |generation| {
        generation.checked_add(1)
    }) {
        Ok(generation) => Some(generation),
        Err(_) => {
            indexing_disabled().store(true, Ordering::Release);
            None
        }
    }
}

pub(super) fn normalized_tool_output_root(root: &Path) -> PathBuf {
    normalized_retention_path(root)
}

pub(super) fn normalized_retention_path(path: &Path) -> PathBuf {
    if let Ok(path) = dunce::canonicalize(path) {
        return path;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(parent) = dunce::canonicalize(parent)
    {
        return parent.join(name);
    }
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|current| current.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

pub(super) fn tool_output_root_for_directory(directory: &Path) -> PathBuf {
    normalized_tool_output_root(directory.parent().unwrap_or_else(|| Path::new(".")))
}

pub(super) fn root_mode_kind(mode: &RetentionRootMode) -> RetentionModeKind {
    match mode {
        RetentionRootMode::Indexed(_) => RetentionModeKind::Indexed,
        RetentionRootMode::Dirty => RetentionModeKind::Dirty,
        RetentionRootMode::Reconciling { .. } => RetentionModeKind::Reconciling,
        RetentionRootMode::ScanOnly { .. } => RetentionModeKind::ScanOnly,
    }
}

fn evict_registry_root_if_needed(registry: &mut RetentionRegistry, keep_root: &Path) {
    if registry.roots.len() < MAX_RETENTION_INDEX_ROOTS || registry.roots.contains_key(keep_root) {
        return;
    }
    let oldest = registry
        .roots
        .iter()
        .min_by_key(|(_, state)| state.last_access)
        .map(|(root, _)| root.clone());
    if let Some(oldest) = oldest {
        registry.roots.remove(&oldest);
    }
}

pub(super) fn insert_dirty_root(registry: &mut RetentionRegistry, root: PathBuf) -> Option<u64> {
    let generation = next_index_generation()?;
    evict_registry_root_if_needed(registry, &root);
    registry.access_clock = registry.access_clock.saturating_add(1);
    registry.roots.insert(
        root,
        RetentionRootState {
            generation,
            mode: RetentionRootMode::Dirty,
            last_access: registry.access_clock,
            last_external_reconciliation: None,
            last_deferred_reconciliation: None,
            unfinished_deferred_rebuilds: 0,
        },
    );
    Some(generation)
}

pub(super) fn capture_retention_token(directory: &Path) -> RetentionIndexToken {
    let root = tool_output_root_for_directory(directory);
    if indexing_disabled().load(Ordering::Acquire) {
        return RetentionIndexToken {
            root,
            generation: None,
            starting_mode: RetentionModeKind::Disabled,
        };
    }
    let mut registry = lock_retention_registry();
    registry.access_clock = registry.access_clock.saturating_add(1);
    let access = registry.access_clock;
    if let Some(state) = registry.roots.get_mut(&root) {
        state.last_access = access;
        return RetentionIndexToken {
            root,
            generation: Some(state.generation),
            starting_mode: root_mode_kind(&state.mode),
        };
    }
    let generation = insert_dirty_root(&mut registry, root.clone());
    RetentionIndexToken {
        root,
        generation,
        starting_mode: if generation.is_some() {
            RetentionModeKind::Dirty
        } else {
            RetentionModeKind::Disabled
        },
    }
}

pub(super) async fn capture_retention_token_async(directory: &Path) -> std::io::Result<RetentionIndexToken> {
    let directory = directory.to_path_buf();
    run_blocking_artifact_io(move || Ok(capture_retention_token(&directory))).await
}

pub(super) fn transition_current_root_to_dirty(registry: &mut RetentionRegistry, root: &Path) {
    let Some(state) = registry.roots.get_mut(root) else {
        let _ = insert_dirty_root(registry, root.to_path_buf());
        return;
    };
    match &mut state.mode {
        RetentionRootMode::Dirty => {
            if let Some(generation) = next_index_generation() {
                state.generation = generation;
            }
        }
        RetentionRootMode::Reconciling { invalidated } => {
            *invalidated = true;
        }
        RetentionRootMode::ScanOnly { .. } => {
            let Some(generation) = next_index_generation() else {
                indexing_disabled().store(true, Ordering::Release);
                return;
            };
            state.generation = generation;
            state.mode = RetentionRootMode::Dirty;
        }
        RetentionRootMode::Indexed(_) => {
            let Some(generation) = next_index_generation() else {
                indexing_disabled().store(true, Ordering::Release);
                return;
            };
            state.generation = generation;
            state.mode = RetentionRootMode::Dirty;
        }
    }
}

pub(super) fn retention_delta_disposition(
    token: &RetentionIndexToken,
    state: &RetentionRootState,
) -> RetentionDeltaDisposition {
    if token.generation != Some(state.generation) {
        return RetentionDeltaDisposition::RejectStale;
    }
    match (token.starting_mode, root_mode_kind(&state.mode)) {
        (RetentionModeKind::Indexed, RetentionModeKind::Indexed) => {
            RetentionDeltaDisposition::ApplyIndexed
        }
        (RetentionModeKind::ScanOnly, RetentionModeKind::ScanOnly) => {
            RetentionDeltaDisposition::IgnoreScanOnly
        }
        _ => RetentionDeltaDisposition::RejectCurrent,
    }
}

pub(super) fn reject_stale_delta(token: &RetentionIndexToken) {
    debug_assert_eq!(
        token.generation.is_none(),
        token.starting_mode == RetentionModeKind::Disabled
    );
    if token.generation.is_none() {
        return;
    }
    let mut registry = lock_retention_registry();
    transition_current_root_to_dirty(&mut registry, &token.root);
}

pub(super) fn note_completed_protection_reconciliation(root: &Path, installed_mode: RetentionModeKind) {
    let mut registry = lock_retention_registry();
    let Some(state) = registry.roots.get_mut(root) else {
        return;
    };
    if installed_mode != RetentionModeKind::Indexed
        && let RetentionRootMode::ScanOnly {
            operations_since_probe,
        } = &mut state.mode
    {
        *operations_since_probe = operations_since_probe.saturating_add(1);
    }
}

pub(super) fn publish_known_record(token: &RetentionIndexToken, record: ArtifactRetentionRecord) {
    let Some(generation) = token.generation else {
        return;
    };
    let mut registry = lock_retention_registry();
    let Some(state) = registry.roots.get_mut(&token.root) else {
        transition_current_root_to_dirty(&mut registry, &token.root);
        return;
    };
    debug_assert_eq!(token.generation, Some(generation));
    let disposition = retention_delta_disposition(token, state);
    if disposition == RetentionDeltaDisposition::RejectStale {
        transition_current_root_to_dirty(&mut registry, &token.root);
        return;
    }
    match disposition {
        RetentionDeltaDisposition::ApplyIndexed => {}
        RetentionDeltaDisposition::IgnoreScanOnly => return,
        RetentionDeltaDisposition::RejectCurrent => {
            transition_current_root_to_dirty(&mut registry, &token.root);
            return;
        }
        RetentionDeltaDisposition::RejectStale => unreachable!("handled above"),
    }
    let invariant_failed = match &mut state.mode {
        RetentionRootMode::Indexed(index) => {
            if index.insert(record) {
                index.note_logical_mutation();
                if index.is_near_limit() && !index.near_limit_reconciled {
                    index.near_limit_pending = true;
                }
                false
            } else {
                true
            }
        }
        RetentionRootMode::Dirty | RetentionRootMode::ScanOnly { .. } => false,
        RetentionRootMode::Reconciling { invalidated } => {
            *invalidated = true;
            false
        }
    };
    if invariant_failed {
        transition_current_root_to_dirty(&mut registry, &token.root);
    }
}

pub(super) fn publish_known_remove(token: &RetentionIndexToken, path: &Path, eviction: bool) {
    let Some(generation) = token.generation else {
        return;
    };
    let path = normalized_retention_path(path);
    let mut registry = lock_retention_registry();
    let Some(state) = registry.roots.get_mut(&token.root) else {
        transition_current_root_to_dirty(&mut registry, &token.root);
        return;
    };
    debug_assert_eq!(token.generation, Some(generation));
    let disposition = retention_delta_disposition(token, state);
    if disposition == RetentionDeltaDisposition::RejectStale {
        transition_current_root_to_dirty(&mut registry, &token.root);
        return;
    }
    match disposition {
        RetentionDeltaDisposition::ApplyIndexed => {}
        RetentionDeltaDisposition::IgnoreScanOnly => return,
        RetentionDeltaDisposition::RejectCurrent => {
            transition_current_root_to_dirty(&mut registry, &token.root);
            return;
        }
        RetentionDeltaDisposition::RejectStale => unreachable!("handled above"),
    }
    match &mut state.mode {
        RetentionRootMode::Indexed(index) => {
            index.remove(&path);
            if !eviction {
                index.note_logical_mutation();
            }
            if !index.is_near_limit() {
                index.near_limit_reconciled = false;
            }
        }
        RetentionRootMode::Dirty | RetentionRootMode::ScanOnly { .. } => {}
        RetentionRootMode::Reconciling { invalidated } => {
            *invalidated = true;
        }
    }
}

pub(super) fn invalidate_root_after_ambiguous_failure(root: &Path) {
    let mut registry = lock_retention_registry();
    let Some(state) = registry.roots.get_mut(root) else {
        let _ = insert_dirty_root(&mut registry, root.to_path_buf());
        return;
    };
    match &mut state.mode {
        RetentionRootMode::Dirty => {
            if let Some(generation) = next_index_generation() {
                state.generation = generation;
            }
        }
        RetentionRootMode::Reconciling { invalidated } => *invalidated = true,
        RetentionRootMode::ScanOnly { .. } => {}
        RetentionRootMode::Indexed(_) => {
            if let Some(generation) = next_index_generation() {
                state.generation = generation;
                state.mode = RetentionRootMode::Dirty;
            }
        }
    }
}
