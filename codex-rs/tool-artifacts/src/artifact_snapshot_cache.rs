//! Windows-only reuse under mandatory write/delete exclusion, not mtime-based
//! invalidation. Unsupported paths and mutable/incomplete captures keep the
//! ordinary full-authentication path. No storage format or public DTO changes.

use super::LogicalArtifactMetadata;
use super::ReadToolOutputError;
use super::ToolOutputArtifactId;
use super::ToolOutputSnapshot;
use super::configure_no_follow_open;
use super::logical_metadata_path;
use super::logical_segment_path;
use super::logical_transaction_path;
use super::metadata_is_reparse_point;
use std::collections::VecDeque;
use std::fs::File;
use std::io::Read;
use std::mem::MaybeUninit;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;
use tokio::runtime::Handle;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use uuid::Uuid;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdInfo, GetFileInformationByHandleEx,
};

pub(super) const LEASE_TTL: Duration = Duration::from_secs(2);
const MAX_ENTRIES: usize = 4;
// A conservative admission charge, not an assertion of allocator-exact RAM.
const MAX_CHARGE: usize = 32 * 1024 * 1024;
const MAX_SEGMENTS: usize = 128;
const MAX_PARENT_HANDLES: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
struct ObjectId(u64, [u8; 16]);

fn object_id(file: &File) -> Option<ObjectId> {
    let mut info = MaybeUninit::<FILE_ID_INFO>::zeroed();
    // SAFETY: the live File owns this handle; the aligned buffer and its exact
    // size match FileIdInfo. The buffer is only used on success.
    let ok = unsafe {
        GetFileInformationByHandleEx(file.as_raw_handle(), FileIdInfo, info.as_mut_ptr().cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32)
    };
    if ok == 0 { return None; }
    // SAFETY: the successful query filled the entire FILE_ID_INFO.
    let info = unsafe { info.assume_init() };
    (info.VolumeSerialNumber != 0 && info.FileId.Identifier != [0; 16])
        .then_some(ObjectId(info.VolumeSerialNumber, info.FileId.Identifier))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FamilyName {
    parent: ObjectId,
    artifact: ToolOutputArtifactId,
}

struct FamilyIdentity {
    name: FamilyName,
    directories: Vec<ObjectId>,
    members: Vec<ObjectId>,
}

#[derive(Clone, Copy)]
enum MutationTarget {
    Directory(ObjectId),
    Member { family: FamilyName, object: ObjectId },
}

impl MutationTarget {
    fn matches(self, family: &FamilyIdentity) -> bool {
        match self {
            Self::Directory(directory) => family.directories.contains(&directory),
            Self::Member { family: name, object } => {
                name == family.name || family.members.contains(&object)
            }
        }
    }
}

fn identity_handle(path: &Path) -> Option<File> {
    let file = File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path).ok()?;
    (!metadata_is_reparse_point(&file.metadata().ok()?)).then_some(file)
}

fn mutation_target(path: &Path) -> Option<MutationTarget> {
    let file = identity_handle(path)?;
    let object = object_id(&file)?;
    let metadata = file.metadata().ok()?;
    if metadata.is_dir() {
        return Some(MutationTarget::Directory(object));
    }
    if !metadata.is_file() { return None; }
    let parent = identity_handle(path.parent()?)?;
    if !parent.metadata().ok()?.is_dir() { return None; }
    // The UUID is the family name across base, meta.json and segment-NNNNNN.
    // Unknown/short-name spellings take the conservative fallback rather than
    // introducing a second path-normalization convention.
    let (artifact, _) = path.file_name()?.to_str()?.split_once('.')?;
    let family = FamilyName { parent: object_id(&parent)?, artifact: artifact.parse().ok()? };
    Some(MutationTarget::Member { family, object })
}

struct Entry {
    path: PathBuf,
    identity: FamilyIdentity,
    snapshot: Arc<ToolOutputSnapshot>,
    expires: Instant,
    charge: usize,
    // Files and every ancestor remain pinned for precisely the cache residency,
    // not the caller's potentially longer-lived Arc to the immutable bytes.
    _lease: Vec<File>,
    _admission: OwnedSemaphorePermit,
}

#[derive(Default)]
struct State {
    entries: VecDeque<Arc<Entry>>,
    // Each guard accounts independently: dropping one cannot unsuppress an
    // overlapping family or unresolved (global) mutation.
    mutations: Vec<(Uuid, Option<MutationTarget>)>,
    worker: Option<Uuid>,
}

impl State {
    fn blocks(&self, family: &FamilyIdentity) -> bool {
        self.mutations.iter().any(|(_, target)| target.is_none_or(|target| target.matches(family)))
    }
}

pub(super) struct SnapshotCache(Mutex<State>, Duration, Arc<Semaphore>);

impl Default for SnapshotCache {
    fn default() -> Self {
        Self(Mutex::default(), LEASE_TTL, Arc::new(Semaphore::new(MAX_ENTRIES)))
    }
}

pub(super) fn shared() -> &'static Arc<SnapshotCache> {
    static CACHE: OnceLock<Arc<SnapshotCache>> = OnceLock::new();
    CACHE.get_or_init(|| Arc::new(SnapshotCache::default()))
}

impl SnapshotCache {
    fn read_entry(path: &Path, entry: &Entry) -> Option<Arc<ToolOutputSnapshot>> {
        // A lease preserves bytes, not current read authority: reopen every
        // content-bearing member under the current access checks.
        (protected_file(path).is_some()
            && protected_file(&logical_metadata_path(path)).is_some()
            && entry.snapshot.metadata.segments.iter().filter(|segment| segment.index != 0)
                .all(|segment| protected_file(&logical_segment_path(path, segment.index)).is_some()))
            .then(|| Arc::clone(&entry.snapshot))
    }

    pub(super) fn read_cached(&self, path: &Path, id: ToolOutputArtifactId) -> Option<Arc<ToolOutputSnapshot>> {
        if !matches!(std::fs::symlink_metadata(logical_transaction_path(path)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            return None;
        }
        let entry = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries.iter().find(|entry| entry.path == path && entry.expires > Instant::now()
                && entry.snapshot.metadata.artifact_id == id.to_string()).cloned()?;
        Self::read_entry(path, &entry)
    }


    pub(super) fn load_with_metadata(
        self: &Arc<Self>,
        path: &Path,
        id: ToolOutputArtifactId,
        loader: impl FnOnce(Option<LogicalArtifactMetadata>) -> Result<Arc<ToolOutputSnapshot>, ReadToolOutputError>,
    ) -> Result<Arc<ToolOutputSnapshot>, ReadToolOutputError> {
        let Ok(runtime) = Handle::try_current() else { return loader(None); };
        // Transaction reconciliation belongs to the uncached owner. Never let a
        // hit conceal a new marker, even one from an interrupted external writer.
        if !matches!(std::fs::symlink_metadata(logical_transaction_path(path)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            let _mutation = self.mutating(path);
            return loader(None);
        }
        let (cached, may_cache, has_mutations) = {
            let state = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            // An announced mutation already removed every matching entry.
            let cached = state.entries.iter()
                .find(|entry| entry.path == path && entry.expires > Instant::now()
                    && entry.snapshot.metadata.artifact_id == id.to_string())
                .cloned();
            let may_cache = !state.mutations.iter().any(|(_, target)| target.is_none());
            (cached, may_cache, !state.mutations.is_empty())
        };
        if let Some(entry) = cached {
            return Self::read_entry(path, &entry).map_or_else(|| loader(None), Ok);
        }
        // Acquire exclusion BEFORE authentication. Acquiring it afterward could
        // bless a same-size replacement using bytes read before the lease.
        let mut lease = if may_cache && (!has_mutations || self.may_protect_path(path)) {
            let removed = {
                let mut state = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let now = Instant::now();
                let mut removed = take_matching_entries(&mut state, |entry| entry.path == path || entry.expires <= now);
                // Preserve ordinary turnover. During mutation, a miss that
                // may have to use the uncached path must not evict unrelated
                // warm entries just to try obtaining an admission permit.
                if state.mutations.is_empty() && state.entries.len() >= MAX_ENTRIES
                    && let Some(entry) = state.entries.pop_front()
                {
                    removed.push(entry);
                }
                removed
            };
            drop(removed);
            // The same admission covers both cold authentication and cached
            // residency, bounding new native handles under concurrent misses.
            self.2.clone().try_acquire_owned().ok().and_then(|permit| {
                let (files, identity, bytes, metadata) = protect_complete_family(path, id)?;
                // Scope comes from the pinned handles, not a pre-open probe.
                // Recheck before authentication and again before publication.
                let blocked = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                    .blocks(&identity);
                (!blocked).then_some((files, identity, bytes, Some(metadata), permit))
            })
        } else { None };
        // The observation is valid only while all family/ancestor exclusions
        // above are still held. Authentication below retains every byte check.
        let metadata = lease.as_mut().and_then(|(_, _, _, metadata, _)| metadata.take());
        let snapshot = loader(metadata)?;
        if let Some((files, identity, metadata_bytes, _, permit)) = lease {
            let charge = snapshot.bytes.len()
                .saturating_add(metadata_bytes.saturating_mul(4))
                .saturating_add(super::structured::snapshot_json_retention_reservation(snapshot.bytes.len()));
            if charge <= MAX_CHARGE {
                self.insert(path, Arc::clone(&snapshot), files, identity, permit, charge, &runtime);
            }
        }
        Ok(snapshot)
    }

    // Preflight only when a writer is already announced. This avoids opening
    // even short-lived exclusion handles on the usual same-family overlap.
    // The post-open check still decides using every actual leased object.
    fn may_protect_path(&self, path: &Path) -> bool {
        let Some(MutationTarget::Member { family, object }) = mutation_target(path) else {
            return false;
        };
        let state = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        !state.mutations.iter().any(|(_, target)| match target {
            None => true,
            Some(MutationTarget::Directory(directory)) => *directory == family.parent,
            Some(MutationTarget::Member { family: other, object: other_object }) => {
                *other == family || *other_object == object
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn insert(self: &Arc<Self>, path: &Path, snapshot: Arc<ToolOutputSnapshot>, files: Vec<File>,
        identity: FamilyIdentity, permit: OwnedSemaphorePermit, charge: usize, runtime: &Handle)
    {
        let entry = Arc::new(Entry { path: path.to_owned(), snapshot, identity, charge,
            expires: Instant::now() + self.1, _lease: files, _admission: permit });
        let mut removed = Vec::new();
        let worker = {
            let mut state = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.blocks(&entry.identity)
                || state.entries.iter().any(|item| item.path == path && item.expires > Instant::now())
            {
                return;
            }
            // An expired entry can still await its cleanup worker. Do not
            // retain two leases for one path or let mutation evict only one.
            removed.extend(take_matching_entries(&mut state, |item| item.path == path));
            while state.entries.len() >= MAX_ENTRIES
                || state.entries.iter().map(|item| item.charge).sum::<usize>() + charge > MAX_CHARGE
            {
                if let Some(item) = state.entries.pop_front() { removed.push(item); }
            }
            state.entries.push_back(entry);
            if state.worker.is_none() {
                let generation = Uuid::new_v4();
                state.worker = Some(generation);
                Some(generation)
            } else { None }
        };
        // Never close files or acquire filesystem/retention locks under State.
        drop(removed);
        if let Some(generation) = worker {
            let cleanup = WorkerCleanup { cache: Arc::clone(self), generation };
            runtime.spawn(async move {
                // Constructed before spawn: runtime shutdown cleans up even if
                // this future is cancelled without ever being polled.
                let cleanup = cleanup;
                loop {
                    let (removed, next) = {
                        let mut state = cleanup.cache.0.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let now = Instant::now();
                        let mut removed = Vec::new();
                        let mut index = 0;
                        while index < state.entries.len() {
                            if state.entries[index].expires <= now {
                                removed.extend(state.entries.remove(index));
                            } else { index += 1; }
                        }
                        let next = state.entries.iter().map(|entry| entry.expires).min();
                        if next.is_none() { state.worker = None; }
                        (removed, next)
                    };
                    drop(removed);
                    let Some(next) = next else { break; };
                    tokio::time::sleep_until(tokio::time::Instant::from_std(next)).await;
                }
            });
        }
    }

    /// For owners that can create a new member, absence itself holds no
    /// lease. A failed identity lookup for any other reason still goes broad.
    pub(super) fn mutating_if_present(self: &Arc<Self>, path: &Path) -> Option<Mutation> {
        if matches!(std::fs::symlink_metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound) {
            return None;
        }
        Some(self.mutating(path))
    }

    /// Drop affected leases before a native write/delete open. Native object
    /// IDs handle case, directory aliases and hard links. An unidentifiable
    /// target retains the previous process-wide conservative barrier.
    /// In-flight authenticating readers retain their ordinary transaction lease.
    pub(super) fn mutating(self: &Arc<Self>, path: &Path) -> Mutation {
        let target = mutation_target(path);
        let generation = Uuid::new_v4();
        let removed = {
            let mut state = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            state.mutations.push((generation, target));
            take_matching_entries(&mut state, |entry| {
                target.is_none_or(|target| target.matches(&entry.identity))
            })
        };
        drop(removed);
        Mutation { cache: Arc::clone(self), generation }
    }
}

fn take_matching_entries(state: &mut State, mut matches: impl FnMut(&Entry) -> bool) -> Vec<Arc<Entry>> {
    let mut removed = Vec::new();
    let mut index = 0;
    while index < state.entries.len() {
        if matches(&state.entries[index]) {
            removed.extend(state.entries.remove(index));
        } else {
            index += 1;
        }
    }
    removed
}

pub(super) struct Mutation { cache: Arc<SnapshotCache>, generation: Uuid }

impl Drop for Mutation {
    fn drop(&mut self) {
        let mut state = self.cache.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.mutations.retain(|(generation, _)| *generation != self.generation);
    }
}

struct WorkerCleanup { cache: Arc<SnapshotCache>, generation: Uuid }

impl Drop for WorkerCleanup {
    fn drop(&mut self) {
        let removed = {
            let mut state = self.cache.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.worker == Some(self.generation) {
                state.worker = None;
                std::mem::take(&mut state.entries)
            } else { VecDeque::new() }
        };
        drop(removed);
    }
}

fn protected_file(path: &Path) -> Option<File> {
    let mut options = File::options();
    options.read(true).share_mode(FILE_SHARE_READ);
    configure_no_follow_open(&mut options);
    let file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    (metadata.is_file() && !metadata_is_reparse_point(&metadata)).then_some(file)
}

fn protect_complete_family(path: &Path, id: ToolOutputArtifactId)
    -> Option<(Vec<File>, FamilyIdentity, usize, LogicalArtifactMetadata)>
{
    let parent = path.parent()?;
    if parent.components().count() > MAX_PARENT_HANDLES { return None; }
    let mut files = codex_file_system::lock_directory_chain(parent).ok()?;
    if files.len() > MAX_PARENT_HANDLES { return None; }
    let directories = files.iter().map(object_id).collect::<Option<Vec<_>>>()?;
    let name = FamilyName { parent: *directories.last()?, artifact: id };
    let base = protected_file(path)?;
    base.try_lock_shared().ok()?;
    let mut members = vec![object_id(&base)?];
    files.push(base);
    let mut sidecar = protected_file(&logical_metadata_path(path))?;
    let length = usize::try_from(sidecar.metadata().ok()?.len()).ok()?;
    if length > MAX_CHARGE / 4 { return None; }
    let mut bytes = Vec::with_capacity(length);
    sidecar.read_to_end(&mut bytes).ok()?;
    let metadata: LogicalArtifactMetadata = serde_json::from_slice(&bytes).ok()?;
    if metadata.version != super::LOGICAL_ARTIFACT_METADATA_VERSION
        || metadata.artifact_id != id.to_string() || !metadata.complete || !metadata.capture_complete
        || metadata.retained_bytes > super::MAX_RAW_OUTPUT_ARTIFACT_BYTES as u64
        || metadata.segments.len() > MAX_SEGMENTS
    { return None; }
    members.push(object_id(&sidecar)?);
    files.push(sidecar);
    for segment in &metadata.segments {
        if segment.index != 0 {
            let file = protected_file(&logical_segment_path(path, segment.index))?;
            members.push(object_id(&file)?);
            files.push(file);
        }
    }
    Some((files, FamilyIdentity { name, directories, members }, bytes.len(), metadata))
}

