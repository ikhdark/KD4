//! Watcher implementation for Darwin's FSEvents API
//!
//! The FSEvents API provides a mechanism to notify clients about directories they ought to re-scan
//! in order to keep their internal data structures up-to-date with respect to the true state of
//! the file system. (For example, when files or directories are created, modified, or removed.) It
//! sends these notifications "in bulk", possibly notifying the client of changes to several
//! directories in a single callback.
//!
//! For more information see the [FSEvents API reference][ref].
//!
//! # Event translation
//!
//! A single FSEvents notification can contain several flags and produce multiple [`Event`]s.
//! Creation and removal flags map to [`EventKind::Create`] and [`EventKind::Remove`], using
//! file or directory kinds when FSEvents supplies that information. Content changes map to
//! [`DataChange::Content`]; metadata flags map to [`MetadataKind::Any`],
//! [`MetadataKind::Ownership`], [`MetadataKind::Extended`], or [`MetadataKind::Other`]
//! (Finder information).
//!
//! Renames use [`RenameMode::Any`], since FSEvents does not pair the old and new paths.
//! A root-change notification carries `info = "root changed"` and is translated as a removal
//! when the removal flag is set, or as [`RenameMode::From`] when only the rename flag is set.
//! Without either hint, it is reported as [`RemoveKind::Any`]. Mount and unmount notifications
//! become [`CreateKind::Other`] and [`RemoveKind::Other`], both with `info = "mount"`.
//!
//! `MustScanSubDirs` produces an [`EventKind::Other`] event with [`Flag::Rescan`]. When supplied,
//! the reason is preserved as `info = "rescan: user dropped"` or `"rescan: kernel dropped"`.
//! Historical-completion notifications (`HistoryDone`) are ignored.
//! Clone flags add `info = "is: clone"` unless the event already has an information attribute;
//! events marked as originating in this process carry its process ID.
//!
//! [ref]: https://developer.apple.com/library/mac/documentation/Darwin/Reference/FSEvents_Ref/

#![allow(non_upper_case_globals, dead_code)]

use crate::paths::{absolute_path, reported_path};
use crate::{
    Config, Error, ErrorKind, EventHandler, EventKindMask, RecursiveMode, Result,
    WatchedPath, Watcher, unbounded,
};
use crate::{PathOp, event::*};
use objc2_core_foundation as cf;
use objc2_core_services as fs;
use std::collections::{BTreeSet, HashMap};
use std::ffi::{CStr, OsStr};
use std::fmt;
use std::ops::Bound;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

bitflags::bitflags! {
    #[repr(C)]
    #[derive(Debug)]
    struct StreamFlags: u32 {
        const NONE = fs::kFSEventStreamEventFlagNone;
        const MUST_SCAN_SUBDIRS = fs::kFSEventStreamEventFlagMustScanSubDirs;
        const USER_DROPPED = fs::kFSEventStreamEventFlagUserDropped;
        const KERNEL_DROPPED = fs::kFSEventStreamEventFlagKernelDropped;
        const IDS_WRAPPED = fs::kFSEventStreamEventFlagEventIdsWrapped;
        const HISTORY_DONE = fs::kFSEventStreamEventFlagHistoryDone;
        const ROOT_CHANGED = fs::kFSEventStreamEventFlagRootChanged;
        const MOUNT = fs::kFSEventStreamEventFlagMount;
        const UNMOUNT = fs::kFSEventStreamEventFlagUnmount;
        const ITEM_CREATED = fs::kFSEventStreamEventFlagItemCreated;
        const ITEM_REMOVED = fs::kFSEventStreamEventFlagItemRemoved;
        const INODE_META_MOD = fs::kFSEventStreamEventFlagItemInodeMetaMod;
        const ITEM_RENAMED = fs::kFSEventStreamEventFlagItemRenamed;
        const ITEM_MODIFIED = fs::kFSEventStreamEventFlagItemModified;
        const FINDER_INFO_MOD = fs::kFSEventStreamEventFlagItemFinderInfoMod;
        const ITEM_CHANGE_OWNER = fs::kFSEventStreamEventFlagItemChangeOwner;
        const ITEM_XATTR_MOD = fs::kFSEventStreamEventFlagItemXattrMod;
        const IS_FILE = fs::kFSEventStreamEventFlagItemIsFile;
        const IS_DIR = fs::kFSEventStreamEventFlagItemIsDir;
        const IS_SYMLINK = fs::kFSEventStreamEventFlagItemIsSymlink;
        const OWN_EVENT = fs::kFSEventStreamEventFlagOwnEvent;
        const IS_HARDLINK = fs::kFSEventStreamEventFlagItemIsHardlink;
        const IS_LAST_HARDLINK = fs::kFSEventStreamEventFlagItemIsLastHardlink;
        const ITEM_CLONED = fs::kFSEventStreamEventFlagItemCloned;
    }
}

const RUNLOOP_STOP_RECHECK_SECONDS: cf::CFTimeInterval = 0.5;

/// FSEvents-based `Watcher` implementation
pub struct FsEventWatcher {
    since_when: Option<fs::FSEventStreamEventId>,
    latency: cf::CFTimeInterval,
    flags: fs::FSEventStreamCreateFlags,
    event_handler: Arc<Mutex<dyn EventHandler>>,
    runloop: Option<RunLoopHandle>,
    watches: HashMap<PathBuf, WatchEntry>,
    // A single spelling may have been watched again after resolving to a different target.
    targets_by_request: HashMap<PathBuf, Vec<PathBuf>>,
    // Mirrors `watches` for subtree lookups; paths sort by component.
    watch_paths: BTreeSet<PathBuf>,
    event_kinds: EventKindMask,
    // Kept across stream replacements and dropped after the final stream is released.
    path_reservation: FseventsPathReservation,
}

// `cf_path` is kept out of `WatchInfo` because `WatchInfo` is shared with the stream
// context, which must stay `Send + Sync`.
#[derive(Debug)]
struct WatchEntry {
    requested_absolute: PathBuf,
    info: WatchInfo,
    cf_path: cf::CFRetained<cf::CFString>,
    device: u64,
    inode: u64,
}

#[derive(Clone, Debug)]
struct WatchInfo {
    is_recursive: bool,
    reported_path: PathBuf,
    user_data: Option<u64>,
    // Exclusive lower bound for events at this path and its direct children.
    since: fs::FSEventStreamEventId,
    // Bound for deeper descendants; reset when enabling recursion.
    deep_since: fs::FSEventStreamEventId,
}

// FSEvents applies the path limit across live streams, so all watcher instances
// in this process must share the same count.
static ACTIVE_FSEVENTS_PATHS: AtomicUsize = AtomicUsize::new(0);

/// One watcher's share of the paths counted in [`ACTIVE_FSEVENTS_PATHS`].
#[derive(Debug)]
struct FseventsPathReservation {
    active_paths: &'static AtomicUsize,
    path_count: usize,
}

impl FseventsPathReservation {
    fn new(active_paths: &'static AtomicUsize) -> Self {
        Self {
            active_paths,
            path_count: 0,
        }
    }

    /// Keeps the existing reservation and reserves any additional replacement roots.
    /// Checks the replacement plus other watchers against `budget`; on failure, returns
    /// the current process-wide count without changing the reservation.
    fn reserve(&mut self, path_count: usize, budget: usize) -> std::result::Result<(), usize> {
        let held = self.path_count;
        #[allow(deprecated, reason = "try_update requires Rust 1.95; our MSRV is 1.91")]
        self.active_paths.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |active_path_count| {
                // Counted without the surplus over `path_count`: the budget may have
                // dropped below what is held since that was reserved.
                let combined_path_count = (active_path_count - held).checked_add(path_count)?;
                (combined_path_count <= budget)
                    .then_some(active_path_count.max(combined_path_count))
            },
        )?;
        self.path_count = held.max(path_count);
        Ok(())
    }

    /// Gives back whatever is held beyond `path_count`.
    fn shrink_to(&mut self, path_count: usize) {
        let surplus = self.path_count.saturating_sub(path_count);
        let previous = self.active_paths.fetch_sub(surplus, Ordering::Relaxed);
        debug_assert!(previous >= surplus);
        self.path_count -= surplus;
    }
}

impl Drop for FseventsPathReservation {
    fn drop(&mut self) {
        self.shrink_to(0);
    }
}

#[derive(Debug)]
struct RunLoopHandle {
    runloop: cf::CFRetained<cf::CFRunLoop>,
    stop_flag: Arc<AtomicBool>,
    thread_handle: thread::JoinHandle<fs::FSEventStreamEventId>,
    recursive_info: Arc<Mutex<HashMap<PathBuf, WatchInfo>>>,
}

impl fmt::Debug for FsEventWatcher {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("FsEventWatcher")
            .field("since_when", &self.since_when)
            .field("latency", &self.latency)
            .field("flags", &self.flags)
            .field("event_handler", &Arc::as_ptr(&self.event_handler))
            .field("runloop", &self.runloop)
            .field("watches", &self.watches)
            .finish()
    }
}

// FsEventWatcher is not Send/Sync automatically.
// It's Send because the pointer is not used in other threads.
unsafe impl Send for FsEventWatcher {}

// It's Sync because all methods that change the mutable state use `&mut self`.
unsafe impl Sync for FsEventWatcher {}

// Keep this in sync with `translate_flags_with`; the callback uses it to avoid path clones.
fn translated_event_count(flags: &StreamFlags) -> usize {
    if flags.contains(StreamFlags::HISTORY_DONE) {
        return 0;
    }

    let mut count = usize::from(flags.contains(StreamFlags::MUST_SCAN_SUBDIRS));

    let root_changed = flags.contains(StreamFlags::ROOT_CHANGED);
    count += usize::from(root_changed);
    count += usize::from(flags.contains(StreamFlags::MOUNT));
    count += usize::from(flags.contains(StreamFlags::UNMOUNT));
    count += usize::from(flags.contains(StreamFlags::ITEM_CREATED));
    count += usize::from(flags.contains(StreamFlags::ITEM_RENAMED) && !root_changed);
    count += usize::from(flags.contains(StreamFlags::INODE_META_MOD));
    count += usize::from(flags.contains(StreamFlags::FINDER_INFO_MOD));
    count += usize::from(flags.contains(StreamFlags::ITEM_CHANGE_OWNER));
    count += usize::from(flags.contains(StreamFlags::ITEM_XATTR_MOD));
    count += usize::from(flags.contains(StreamFlags::ITEM_MODIFIED));
    count += usize::from(flags.contains(StreamFlags::ITEM_REMOVED) && !root_changed);
    count
}

fn translate_flags_with(flags: StreamFlags, mut emit: impl FnMut(Event)) {
    // HistoryDone marks the end of replay and carries no filesystem change.
    if flags.contains(StreamFlags::HISTORY_DONE) {
        return;
    }

    // `ITEM_CLONED` can be present alongside other flags (including create/modify/remove).
    // Preserve any existing `info` (like "root changed"), but annotate otherwise so downstream
    // can detect and filter clone-related events. See https://github.com/notify-rs/notify/issues/465.
    let clone_related = flags.contains(StreamFlags::ITEM_CLONED);
    let own_process_id = if flags.contains(StreamFlags::OWN_EVENT) {
        Some(std::process::id())
    } else {
        None
    };

    let mut emit_event = |mut ev: Event| {
        if clone_related && ev.info().is_none() {
            ev.attrs.set_info("is: clone");
        }
        if let Some(process_id) = own_process_id {
            ev.attrs.set_process_id(process_id);
        }
        emit(ev);
    };

    // FSEvents provides two possible hints as to why events were dropped,
    // however documentation on what those mean is scant, so we just pass them
    // through in the info attr field. The intent is clear enough, and the
    // additional information is provided if the user wants it.
    if flags.contains(StreamFlags::MUST_SCAN_SUBDIRS) {
        let e = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        emit_event(if flags.contains(StreamFlags::USER_DROPPED) {
            e.set_info("rescan: user dropped")
        } else if flags.contains(StreamFlags::KERNEL_DROPPED) {
            e.set_info("rescan: kernel dropped")
        } else {
            e
        });
    }

    // A watched root changed (renamed or removed). If the flags provide a hint,
    // prefer that over guessing. Otherwise, treat it as a removal to avoid
    // misclassifying a delete as a rename.
    let root_changed = flags.contains(StreamFlags::ROOT_CHANGED);
    if root_changed {
        let kind = if flags.contains(StreamFlags::ITEM_REMOVED) {
            if flags.contains(StreamFlags::IS_DIR) {
                EventKind::Remove(RemoveKind::Folder)
            } else if flags.contains(StreamFlags::IS_FILE) {
                EventKind::Remove(RemoveKind::File)
            } else {
                EventKind::Remove(RemoveKind::Any)
            }
        } else if flags.contains(StreamFlags::ITEM_RENAMED) {
            EventKind::Modify(ModifyKind::Name(RenameMode::From))
        } else {
            EventKind::Remove(RemoveKind::Any)
        };

        emit_event(Event::new(kind).set_info("root changed"));
    }

    // A path was mounted at the event path; we treat that as a create.
    if flags.contains(StreamFlags::MOUNT) {
        emit_event(Event::new(EventKind::Create(CreateKind::Other)).set_info("mount"));
    }

    // A path was unmounted at the event path; we treat that as a remove.
    if flags.contains(StreamFlags::UNMOUNT) {
        emit_event(Event::new(EventKind::Remove(RemoveKind::Other)).set_info("mount"));
    }

    if flags.contains(StreamFlags::ITEM_CREATED) {
        emit_event(if flags.contains(StreamFlags::IS_DIR) {
            Event::new(EventKind::Create(CreateKind::Folder))
        } else if flags.contains(StreamFlags::IS_FILE) {
            Event::new(EventKind::Create(CreateKind::File))
        } else {
            let e = Event::new(EventKind::Create(CreateKind::Other));
            if flags.contains(StreamFlags::IS_SYMLINK) {
                e.set_info("is: symlink")
            } else if flags.contains(StreamFlags::IS_HARDLINK) {
                e.set_info("is: hardlink")
            } else if flags.contains(StreamFlags::ITEM_CLONED) {
                e.set_info("is: clone")
            } else {
                Event::new(EventKind::Create(CreateKind::Any))
            }
        });
    }

    // FSEvents provides no mechanism to associate the old and new sides of a
    // rename event.
    // Avoid emitting duplicate events around a root change by checking `root_changed`.
    if flags.contains(StreamFlags::ITEM_RENAMED) && !root_changed {
        emit_event(Event::new(EventKind::Modify(ModifyKind::Name(
            RenameMode::Any,
        ))));
    }

    // This is only described as "metadata changed", but it may be that it's
    // only emitted for some more precise subset of events... if so, will need
    // amending, but for now we have an Any-shaped bucket to put it in.
    if flags.contains(StreamFlags::INODE_META_MOD) {
        emit_event(Event::new(EventKind::Modify(ModifyKind::Metadata(
            MetadataKind::Any,
        ))));
    }

    if flags.contains(StreamFlags::FINDER_INFO_MOD) {
        emit_event(
            Event::new(EventKind::Modify(ModifyKind::Metadata(MetadataKind::Other)))
                .set_info("meta: finder info"),
        );
    }

    if flags.contains(StreamFlags::ITEM_CHANGE_OWNER) {
        emit_event(Event::new(EventKind::Modify(ModifyKind::Metadata(
            MetadataKind::Ownership,
        ))));
    }

    if flags.contains(StreamFlags::ITEM_XATTR_MOD) {
        emit_event(Event::new(EventKind::Modify(ModifyKind::Metadata(
            MetadataKind::Extended,
        ))));
    }

    // This is specifically described as a data change, which we take to mean
    // is a content change.
    if flags.contains(StreamFlags::ITEM_MODIFIED) {
        emit_event(Event::new(EventKind::Modify(ModifyKind::Data(
            DataChange::Content,
        ))));
    }

    // Avoid emitting duplicate events around a root change by checking `root_changed`.
    if flags.contains(StreamFlags::ITEM_REMOVED) && !root_changed {
        emit_event(if flags.contains(StreamFlags::IS_DIR) {
            Event::new(EventKind::Remove(RemoveKind::Folder))
        } else if flags.contains(StreamFlags::IS_FILE) {
            Event::new(EventKind::Remove(RemoveKind::File))
        } else {
            let e = Event::new(EventKind::Remove(RemoveKind::Other));
            if flags.contains(StreamFlags::IS_SYMLINK) {
                e.set_info("is: symlink")
            } else if flags.contains(StreamFlags::IS_HARDLINK) {
                e.set_info("is: hardlink")
            } else if flags.contains(StreamFlags::ITEM_CLONED) {
                e.set_info("is: clone")
            } else {
                Event::new(EventKind::Remove(RemoveKind::Any))
            }
        });
    }
}

struct StreamContextInfo {
    event_handler: Arc<Mutex<dyn EventHandler>>,
    recursive_info: Arc<Mutex<HashMap<PathBuf, WatchInfo>>>,
    event_kinds: EventKindMask,
}

// Free the context when the stream created by `FSEventStreamCreate` is released.
unsafe extern "C-unwind" fn release_context(info: *const libc::c_void) {
    // Safety:
    // - The [documentation] for `FSEventStreamContext` states that `release` is only
    //   called when the stream is deallocated, so it is safe to convert `info` back into a
    //   box and drop it.
    //
    // [docs]: https://developer.apple.com/documentation/coreservices/fseventstreamcontext?language=objc
    unsafe {
        drop(Box::from_raw(
            info as *const StreamContextInfo as *mut StreamContextInfo,
        ));
    }
}

impl FsEventWatcher {
    fn from_event_handler(
        event_handler: Arc<Mutex<dyn EventHandler>>,
        event_kinds: EventKindMask,
        latency: cf::CFTimeInterval,
    ) -> Result<Self> {
        Ok(FsEventWatcher {
            since_when: None,
            latency,
            flags: fs::kFSEventStreamCreateFlagFileEvents
                | fs::kFSEventStreamCreateFlagNoDefer
                | fs::kFSEventStreamCreateFlagWatchRoot,
            event_handler,
            runloop: None,
            watches: HashMap::new(),
            targets_by_request: HashMap::new(),
            watch_paths: BTreeSet::new(),
            event_kinds,
            path_reservation: FseventsPathReservation::new(&ACTIVE_FSEVENTS_PATHS),
        })
    }

    fn watch_inner(&mut self, path: &Path, config: crate::WatchPathConfig) -> Result<()> {
        let (canonical_path, previous) = self.append_path(path, config)?;
        let entry = &self.watches[&canonical_path];
        let unchanged = previous.as_ref().is_some_and(|previous| {
            previous.device == entry.device
                && previous.inode == entry.inode
                && previous.info.is_recursive == entry.info.is_recursive
        });
        if (unchanged || self.is_covered(&canonical_path, entry.device))
            && let Some(runloop) = &self.runloop
        {
            // The stream already delivers these events. Update the callback's path
            // representation and recursive mode without rebuilding the stream.
            runloop
                .recursive_info
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(canonical_path, entry.info.clone());
            return Ok(());
        }

        if let Err(err) = self.reserve_roots(self.stream_roots().count()) {
            self.set_watch(canonical_path, previous);
            return Err(err.add_path(path.into()));
        }
        self.restart()
    }

    fn unwatch_inner(&mut self, path: &Path) -> Result<()> {
        let (canonical_path, entry) = self.remove_path(path)?;
        if self.is_covered(&canonical_path, entry.device)
            && let Some(runloop) = &self.runloop
        {
            runloop
                .recursive_info
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&canonical_path);
            return Ok(());
        }

        // Without a recursive watch, the watches it covered become stream roots.
        if let Err(err) = self.reserve_roots(self.stream_roots().count()) {
            self.set_watch(canonical_path, Some(entry));
            return Err(err.add_path(path.into()));
        }
        self.restart()
    }

    #[expect(
        clippy::result_large_err,
        reason = "Match Watcher::update_paths without boxing its public batch error"
    )]
    fn update_paths_inner(
        &mut self,
        ops: Vec<crate::PathOp>,
    ) -> crate::StdResult<(), crate::UpdatePathsError> {
        if ops.is_empty() {
            return Ok(());
        }
        let previous_roots: HashMap<_, _> = self
            .stream_roots()
            .map(|(path, entry)| (path.clone(), (entry.device, entry.inode)))
            .collect();
        let mut roots = previous_roots.len();

        let result = crate::update_paths(ops, |op| {
            let change = match &op {
                PathOp::Watch(path, config) => self
                    .watch_entry(path, config.clone())
                    .map(|(canonical_path, entry)| (canonical_path, Some(entry))),
                PathOp::Unwatch(path) => self
                    .watched_path(path)
                    .map(|canonical_path| (canonical_path, None)),
            };
            let (canonical_path, entry) = match change {
                Ok(change) => change,
                Err(err) => return Err((op, err)),
            };

            // Only this path's subtree can gain or lose roots. Include descendants
            // when its recursive coverage changes.
            let covers = |entry: Option<&WatchEntry>| {
                entry
                    .filter(|entry| {
                        entry.info.is_recursive && !self.is_covered(&canonical_path, entry.device)
                    })
                    .map(|entry| entry.device)
            };
            let nested = covers(self.watches.get(&canonical_path)) != covers(entry.as_ref());
            let before = self.roots_at(&canonical_path, nested);
            let previous = self.set_watch(canonical_path.clone(), entry);
            let after = self.roots_at(&canonical_path, nested);
            if let Err(err) = self.reserve_roots(roots + after - before) {
                self.set_watch(canonical_path, previous);
                let err = err.add_path(op.as_path().into());
                return Err((op, err));
            }
            roots = roots + after - before;
            Ok(())
        });

        let root_count = self.stream_roots().count();
        debug_assert_eq!(roots, root_count);
        let roots_unchanged = root_count == previous_roots.len()
            && self.stream_roots().all(|(path, entry)| {
                previous_roots.get(path) == Some(&(entry.device, entry.inode))
            });
        if roots_unchanged && let Some(runloop) = &self.runloop {
            *runloop
                .recursive_info
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = self
                .watches
                .iter()
                .map(|(path, entry)| (path.clone(), entry.info.clone()))
                .collect();
            // Operations that cancelled out may have reserved more than the stream uses.
            self.path_reservation.shrink_to(previous_roots.len());
            return result;
        }

        match self.restart() {
            Err(run_error) => match result {
                Ok(()) => Err(crate::UpdatePathsError {
                    source: run_error,
                    origin: None,
                    remaining: Default::default(),
                }),
                Err(path_op_error) => {
                    log::error!(
                        "Unable to run fsevents watcher after updating paths error: {run_error:?}"
                    );
                    Err(path_op_error)
                }
            },
            Ok(()) => result,
        }
    }

    /// Reserves replacement roots while retaining the running stream's reservation.
    fn reserve_roots(&mut self, roots: usize) -> Result<()> {
        // Over roughly RLIMIT_NOFILE/10 paths across all live streams, FSEvents
        // closes fd 0, which this process owns. The corruption then surfaces as
        // EBADF on unrelated files.
        let budget = fsevents_path_budget().unwrap_or(usize::MAX);
        self.path_reservation
            .reserve(roots, budget)
            .map_err(|active_path_count| {
                log::error!(
                    "refusing to watch {roots} FSEvents paths: {active_path_count} are active in \
                     this process and the safe limit is {budget}. Raise RLIMIT_NOFILE, watch \
                     fewer paths, or use macos_kqueue."
                );
                Error::new(ErrorKind::MaxFilesWatch)
            })
    }

    /// Replaces the stream after the caller has reserved its new roots.
    fn restart(&mut self) -> Result<()> {
        self.stop();
        let result = self.run();
        // The old stream is released: give back what the new one does not use.
        let roots = if self.is_running() {
            self.stream_roots().count()
        } else {
            0
        };
        self.path_reservation.shrink_to(roots);
        result
    }

    #[inline]
    fn is_running(&self) -> bool {
        self.runloop.is_some()
    }

    fn stop(&mut self) {
        if !self.is_running() {
            return;
        }

        if let Some(RunLoopHandle {
            runloop,
            stop_flag,
            thread_handle,
            ..
        }) = self.runloop.take()
        {
            // Don't wait for the runloop to become "waiting" before stopping; if the
            // stream is under heavy load that can delay shutdown indefinitely.
            stop_flag.store(true, Ordering::Release);
            runloop.stop();
            runloop.wake_up();
            // Wait for the thread to shut down.
            self.since_when = Some(thread_handle.join().expect("thread to shut down"));
        }
    }

    fn remove_path(&mut self, path: &Path) -> Result<(PathBuf, WatchEntry)> {
        let path = self.watched_path(path)?;
        let entry = self.set_watch(path.clone(), None);
        entry
            .map(|entry| (path, entry))
            .ok_or_else(Error::watch_not_found)
    }

    /// The path that the watch on `path` is registered under.
    fn watched_path(&self, path: &Path) -> Result<PathBuf> {
        let requested = absolute_path(path)?;
        if let Some(targets) = self.targets_by_request.get(&requested) {
            return match targets.as_slice() {
                // The spelling still identifies its original registration, even if
                // the symlink now points at a different watched file.
                [target] => Ok(target.clone()),
                // A caller explicitly watched the same spelling after it changed targets.
                // Use the current target only if it identifies one of those registrations.
                _ => requested
                    .canonicalize()
                    .ok()
                    .filter(|target| targets.contains(target))
                    .ok_or_else(|| Error::watch_not_found().add_path(path.to_path_buf())),
            };
        }

        let target = requested.canonicalize().unwrap_or(requested);
        if self.watches.contains_key(&target) {
            Ok(target)
        } else {
            Err(Error::watch_not_found())
        }
    }

    fn append_path(
        &mut self,
        path: &Path,
        config: crate::WatchPathConfig,
    ) -> Result<(PathBuf, Option<WatchEntry>)> {
        let (canonical_path, entry) = self.watch_entry(path, config)?;
        let previous = self.set_watch(canonical_path.clone(), Some(entry));
        Ok((canonical_path, previous))
    }

    /// Prepares a watch entry without changing registrations.
    // https://github.com/thibaudgg/rb-fsevent/blob/master/ext/fsevent_watch/main.c
    fn watch_entry(
        &self,
        path: &Path,
        config: crate::WatchPathConfig,
    ) -> Result<(PathBuf, WatchEntry)> {
        let requested_absolute = absolute_path(path).map_err(|err| err.add_path(path.into()))?;
        let watch_error = |err| Error::io_watch(err).add_path(path.into());
        let canonical_path = requested_absolute.canonicalize().map_err(watch_error)?;
        let metadata = std::fs::metadata(&canonical_path).map_err(watch_error)?;
        let Some(cf_path) = path_to_cfstring_ref(&canonical_path) else {
            // Keep an actual I/O error if the path disappeared or became inaccessible.
            // The Core Foundation conversion itself only reports success or failure.
            std::fs::metadata(&canonical_path).map_err(watch_error)?;
            return Err(
                Error::generic("unable to resolve the path for FSEvents").add_path(path.into()),
            );
        };
        let (device, inode) = (metadata.dev(), metadata.ino());

        // Keep queued events when rewatching the same target; only newly added
        // recursive coverage starts at the current ID.
        let is_recursive = config.recursive_mode().is_recursive();
        let now = || unsafe { fs::FSEventsGetCurrentEventId() };
        let previous = self
            .watches
            .get(&canonical_path)
            .filter(|previous| previous.device == device && previous.inode == inode)
            .map(|previous| &previous.info);
        let (since, deep_since) = match previous {
            Some(previous) if previous.is_recursive || !is_recursive => {
                (previous.since, previous.deep_since)
            }
            Some(previous) => (previous.since, now()),
            None => {
                let now = now();
                (now, now)
            }
        };

        let entry = WatchEntry {
            requested_absolute,
            info: WatchInfo {
                is_recursive,
                reported_path: path.to_path_buf(),
                user_data: config.user_data(),
                since,
                deep_since,
            },
            cf_path,
            device,
            inode,
        };
        Ok((canonical_path, entry))
    }

    /// Updates the watch map and both path indexes, returning the previous entry.
    fn set_watch(&mut self, path: PathBuf, entry: Option<WatchEntry>) -> Option<WatchEntry> {
        if let Some(previous) = self.watches.get(&path)
            && let std::collections::hash_map::Entry::Occupied(mut request) =
                self.targets_by_request.entry(previous.requested_absolute.clone())
        {
            request.get_mut().retain(|target| target != &path);
            if request.get().is_empty() {
                request.remove();
            }
        }
        match entry {
            Some(entry) => {
                self.targets_by_request
                    .entry(entry.requested_absolute.clone())
                    .or_default()
                    .push(path.clone());
                self.watch_paths.insert(path.clone());
                self.watches.insert(path, entry)
            }
            None => {
                self.watch_paths.remove(&path);
                self.watches.remove(&path)
            }
        }
    }

    /// Counts roots at `path`, including descendants only when `nested` is set.
    fn roots_at(&self, path: &Path, nested: bool) -> usize {
        self.watch_paths
            .range::<Path, _>((Bound::Included(path), Bound::Unbounded))
            .take_while(|watched| {
                if nested {
                    watched.starts_with(path)
                } else {
                    watched.as_path() == path
                }
            })
            .filter(|watched| !self.is_covered(watched, self.watches[*watched].device))
            .count()
    }

    // A recursive watch covers nested watches on the same volume. Non-recursive
    // ancestors may filter out deeper events, and FSEvents may not cross mounts.
    fn is_covered(&self, path: &Path, device: u64) -> bool {
        path.ancestors().skip(1).any(|ancestor| {
            self.watches
                .get(ancestor)
                .is_some_and(|covering| covering.info.is_recursive && covering.device == device)
        })
    }

    fn stream_roots(&self) -> impl Iterator<Item = (&PathBuf, &WatchEntry)> {
        self.watches
            .iter()
            .filter(|(path, entry)| !self.is_covered(path, entry.device))
    }

    fn stream_paths(&self) -> cf::CFRetained<cf::CFMutableArray<cf::CFString>> {
        let paths: cf::CFRetained<cf::CFMutableArray<cf::CFString>> = cf::CFMutableArray::empty();
        for (_, entry) in self.stream_roots() {
            paths.append(&entry.cf_path);
        }
        paths
    }

    fn run(&mut self) -> Result<()> {
        let stream_paths = self.stream_paths();
        if stream_paths.is_empty() {
            self.since_when = None;
            return Ok(());
        }

        // Already held unless an earlier stream failed to start and gave it back.
        self.reserve_roots(stream_paths.iter().count())?;

        // The stream owns the callback context. Creation and spawn failures clean it up;
        // panics before cleanup can still leak it.
        let recursive_info = Arc::new(Mutex::new(
            self.watches
                .iter()
                .map(|(path, entry)| (path.clone(), entry.info.clone()))
                .collect(),
        ));
        let context = Box::into_raw(Box::new(StreamContextInfo {
            event_handler: self.event_handler.clone(),
            recursive_info: recursive_info.clone(),
            event_kinds: self.event_kinds,
        }));

        let stream_context = fs::FSEventStreamContext {
            version: 0,
            info: context as *mut libc::c_void,
            retain: None,
            release: Some(release_context),
            copyDescription: None,
        };

        // A concrete initial ID preserves pending events across restarts before the first callback.
        // All roots resume from the same ID; watch_for filters events predating each watch.
        let since_when = self
            .since_when
            .unwrap_or_else(|| unsafe { fs::FSEventsGetCurrentEventId() });
        let stream = unsafe {
            fs::FSEventStreamCreate(
                cf::kCFAllocatorDefault,
                Some(callback),
                &stream_context as *const _ as *mut _,
                stream_paths.as_opaque(),
                since_when,
                self.latency,
                self.flags,
            )
        };
        if stream.is_null() {
            // SAFETY: Apple documents `release` as called only when the stream is
            // deallocated. No stream was created, so we still own the context.
            unsafe {
                release_context(context.cast());
            }
            log::error!("FSEventStreamCreate returned NULL");
            return Err(Error::new(ErrorKind::WatchStartFailed));
        }

        // Wrapper to help send CFRunLoop types across threads.
        struct CFRunLoopSendWrapper(cf::CFRetained<cf::CFRunLoop>);

        // Safety:
        // - According to the Apple documentation, it's safe to move `CFRunLoop`s across threads.
        //   https://developer.apple.com/library/archive/documentation/Cocoa/Conceptual/Multithreading/ThreadSafetySummary/ThreadSafetySummary.html
        unsafe impl Send for CFRunLoopSendWrapper {}

        // Wrapper to help send FSEventStreamRef types across threads.
        struct FSEventStreamSendWrapper(fs::FSEventStreamRef);

        // SAFETY: The stream is moved before it is scheduled or started. If spawning succeeds,
        // only the receiving thread accesses it: it schedules, starts, stops, invalidates and
        // releases the stream on its own runloop. The stream owns its boxed StreamContextInfo until
        // release_context runs; shared handler and watch data are protected by Arc<Mutex<_>>.
        // See Apple's create-then-schedule lifecycle:
        // https://developer.apple.com/library/archive/documentation/Darwin/Conceptual/FSEvents_ProgGuide/UsingtheFSEventsFramework/UsingtheFSEventsFramework.html
        unsafe impl Send for FSEventStreamSendWrapper {}

        // move into thread
        let stream_to_send = FSEventStreamSendWrapper(stream);

        // channel to pass runloop around
        let (rl_tx, rl_rx) = unbounded();

        // Used to stop the runloop thread without relying on privileged APIs or
        // on `CFRunLoopIsWaiting()` becoming true under heavy event load.
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_flag_thread = Arc::clone(&stop_flag);

        let thread_handle = thread::Builder::new()
            .name("notify-rs fsevents loop".to_string())
            .spawn(move || {
                let _ = &stream_to_send;
                let stream = stream_to_send.0;

                unsafe {
                    // Safety:
                    // This may panic if OOM occurs.
                    // Related: https://github.com/madsmtm/objc2/issues/797
                    let cur_runloop =
                        cf::CFRunLoop::current().expect("Failed to get current runloop");

                    #[allow(deprecated)]
                    fs::FSEventStreamScheduleWithRunLoop(
                        stream,
                        &cur_runloop,
                        cf::kCFRunLoopDefaultMode.expect("Failed to get default runloop mode"),
                    );
                    if !fs::FSEventStreamStart(stream) {
                        fs::FSEventStreamInvalidate(stream);
                        fs::FSEventStreamRelease(stream);
                        log::error!("FSEventStreamStart returned false");
                        rl_tx
                            .send(Err(Error::new(ErrorKind::WatchStartFailed)))
                            .expect("Unable to send error for FSEventStreamStart");
                        return since_when;
                    }

                    // `stop()` will call `CFRunLoopStop` + `CFRunLoopWakeUp` and then join this
                    // thread.
                    rl_tx
                        .send(Ok(CFRunLoopSendWrapper(cur_runloop)))
                        .expect("Unable to send runloop to watcher");

                    // `CFRunLoopStop` is discarded if `stop()` calls it before this thread
                    // enters the runloop, so re-check the stop flag after each bounded run.
                    while !stop_flag_thread.load(Ordering::Acquire) {
                        let result = cf::CFRunLoop::run_in_mode(
                            cf::kCFRunLoopDefaultMode,
                            RUNLOOP_STOP_RECHECK_SECONDS,
                            false,
                        );
                        if result == cf::CFRunLoopRunResult::Finished {
                            break;
                        }
                    }
                    fs::FSEventStreamStop(stream);
                    // The runloop has finished all callbacks. Preserve the last
                    // delivered ID before releasing the stream so its replacement
                    // also receives events queued before or during the restart.
                    // RootChanged events have ID zero; never rewind past the
                    // point where this stream started.
                    let since_when = fs::FSEventStreamGetLatestEventId(stream).max(since_when);
                    fs::FSEventStreamInvalidate(stream);
                    fs::FSEventStreamRelease(stream);
                    since_when
                }
            })
            .inspect_err(|_| {
                // SAFETY: Spawning failed, so no thread has used the stream. Releasing it
                // also frees its context. It was never scheduled, so do not invalidate it.
                unsafe { fs::FSEventStreamRelease(stream) };
            })?;
        // block until runloop has been sent
        let runloop_wrapper = match rl_rx.recv() {
            Ok(Ok(runloop_wrapper)) => runloop_wrapper,
            Ok(Err(err)) => {
                thread_handle
                    .join()
                    .expect("thread to shut down after FSEvent stream startup failure");
                return Err(err);
            }
            Err(_) => {
                thread_handle
                    .join()
                    .expect("thread to shut down after FSEvent stream startup channel close");
                return Err(Error::generic(
                    "unable to receive FSEvent stream startup result",
                ));
            }
        };
        self.runloop = Some(RunLoopHandle {
            runloop: runloop_wrapper.0,
            stop_flag,
            thread_handle,
            recursive_info,
        });

        Ok(())
    }
}

// A twelfth rather than a tenth: the edge also shifts with how many descriptors
// the process already holds.
fn fsevents_path_budget() -> Option<usize> {
    let mut limit = unsafe { std::mem::zeroed::<libc::rlimit>() };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return None;
    }
    let soft = usize::try_from(limit.rlim_cur).ok()?;
    Some(soft / 12)
}

unsafe extern "C-unwind" fn callback(
    stream_ref: fs::ConstFSEventStreamRef,
    info: *mut libc::c_void,
    num_events: libc::size_t,                          // size_t numEvents
    event_paths: NonNull<libc::c_void>,                // void *eventPaths
    event_flags: NonNull<fs::FSEventStreamEventFlags>, // const FSEventStreamEventFlags eventFlags[]
    event_ids: NonNull<fs::FSEventStreamEventId>,      // const FSEventStreamEventId eventIds[]
) {
    // Never unwind into CoreServices; if something goes wrong, drop the events and log.
    // This also protects against panics from user-provided `EventHandler` implementations.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        callback_impl(
            stream_ref,
            info,
            num_events,
            event_paths,
            event_flags,
            event_ids,
        )
    }))
    .map_err(|_| {
        log::error!("panic in FSEvents callback; dropping pending events");
    });
}

/// Finds the most specific watch whose coverage of `path` began before `event_id`.
/// Newer watches are skipped so queued events can reach a recursive ancestor.
/// `None` skips the ID check.
///
/// Looks up the path and its ancestors by hash, without scanning all watches.
fn watch_for<'a>(
    recursive_info: &'a HashMap<PathBuf, WatchInfo>,
    path: &Path,
    event_id: Option<fs::FSEventStreamEventId>,
) -> Option<(&'a PathBuf, &'a WatchInfo)> {
    let is_after = |since| event_id.is_none_or(|event_id| event_id > since);
    if let Some(watch) = recursive_info
        .get_key_value(path)
        .filter(|(_, watch_info)| is_after(watch_info.since))
    {
        return Some(watch);
    }
    path.ancestors()
        .skip(1)
        .enumerate()
        .find_map(|(depth, ancestor)| {
            let (watch_path, watch_info) = recursive_info.get_key_value(ancestor)?;
            // Any watch matches its direct children.
            let since = if depth == 0 {
                watch_info.since
            } else if watch_info.is_recursive {
                watch_info.deep_since
            } else {
                return None;
            };
            is_after(since).then_some((watch_path, watch_info))
        })
}

unsafe fn callback_impl(
    _stream_ref: fs::ConstFSEventStreamRef,
    info: *mut libc::c_void,
    num_events: libc::size_t,                          // size_t numEvents
    event_paths: NonNull<libc::c_void>,                // void *eventPaths
    event_flags: NonNull<fs::FSEventStreamEventFlags>, // const FSEventStreamEventFlags eventFlags[]
    event_ids: NonNull<fs::FSEventStreamEventId>,      // const FSEventStreamEventId eventIds[]
) {
    let event_paths = event_paths.as_ptr() as *const *const libc::c_char;
    // SAFETY: The stream owns this boxed context and releases it only after callbacks finish.
    let info = unsafe { &*(info as *const StreamContextInfo) };
    let event_handler_mutex = &info.event_handler;
    let event_kinds = info.event_kinds;
    let mut event_handler_guard = None;

    for p in 0..num_events {
        // Paths are not guaranteed to be valid UTF-8 (e.g. NFS); keep them as raw bytes.
        // SAFETY: FSEvents provides `num_events` valid, NUL-terminated paths for this callback.
        let path = unsafe { CStr::from_ptr(*event_paths.add(p)) };
        let path = Path::new(OsStr::from_bytes(path.to_bytes()));

        // SAFETY: FSEvents provides `num_events` flags, and `p` is within that range.
        let raw_flag = unsafe { *event_flags.as_ptr().add(p) };
        let flag = StreamFlags::from_bits_truncate(raw_flag);
        let unknown_bits = raw_flag & !StreamFlags::all().bits();
        if unknown_bits != 0 {
            // `FSEventStreamEventFlags` is an extensible bitfield; tolerate future flags.
            log::trace!("unknown FSEventStreamEventFlags bits: 0x{unknown_bits:08x}");
        }

        // SAFETY: FSEvents provides `num_events` IDs, and `p` is within that range.
        let event_id = unsafe { *event_ids.as_ptr().add(p) };
        // Keep ID-zero events (such as RootChanged) and rescan notices regardless of watch age.
        let event_id =
            Some(event_id).filter(|&id| id != 0 && !flag.contains(StreamFlags::MUST_SCAN_SUBDIRS));

        let recursive_info = info
            .recursive_info
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some((watch_path, watch_info)) = watch_for(&recursive_info, path, event_id) else {
            // FSEvents reports MustScanSubDirs at an ancestor of the
            // registered watches (often `/` or the common parent). Those
            // paths fail membership, but the recovery notice must still
            // reach the handler.
            if flag.contains(StreamFlags::MUST_SCAN_SUBDIRS) {
                drop(recursive_info);
                let mut ev = Event::new(EventKind::Other).set_flag(Flag::Rescan);
                ev = if flag.contains(StreamFlags::USER_DROPPED) {
                    ev.set_info("rescan: user dropped")
                } else if flag.contains(StreamFlags::KERNEL_DROPPED) {
                    ev.set_info("rescan: kernel dropped")
                } else {
                    ev
                };
                ev.paths.push(path.to_path_buf());
                if event_kinds.matches(&ev.kind) {
                    let event_handler = event_handler_guard.get_or_insert_with(|| {
                        match event_handler_mutex.lock() {
                            Ok(guard) => guard,
                            Err(poisoned) => poisoned.into_inner(),
                        }
                    });
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        event_handler.handle_event(Ok(ev));
                    }))
                    .map_err(|_| {
                        log::error!("panic in FSEvents event handler; dropping event");
                    });
                }
            }
            continue;
        };
        let translated_count = translated_event_count(&flag);
        if translated_count == 0 {
            continue;
        }
        // Most FSEvents flags produce one Event; move the reported path in that case.
        let mut event_path = Some(reported_path(watch_path, &watch_info.reported_path, path));
        let user_data = watch_info.user_data;
        // Do not hold the watch information lock while invoking user code.
        drop(recursive_info);
        let single_translated_event = translated_count == 1;

        log::trace!("FSEvent: path = `{}`, flag = {:?}", path.display(), flag);

        translate_flags_with(flag, |mut ev| {
            // Filter events based on EventKindMask before adding the path.
            if !event_kinds.matches(&ev.kind) {
                return;
            }
            if let Some(user_data) = user_data {
                ev = ev.set_user_data(user_data);
            }
            if single_translated_event {
                ev.paths
                    .push(event_path.take().expect("single translated event path"));
            } else {
                ev.paths
                    .push(event_path.as_ref().expect("translated event path").clone());
            }

            let event_handler =
                event_handler_guard.get_or_insert_with(|| match event_handler_mutex.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                });
            // Protect against panicking event handlers, which would otherwise unwind into
            // the CoreServices callback.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                event_handler.handle_event(Ok(ev));
            }))
            .map_err(|_| {
                log::error!("panic in FSEvents event handler; dropping event");
            });
        });
    }
}

impl Watcher for FsEventWatcher {
    /// Create a new watcher.
    fn new<F: EventHandler>(event_handler: F, config: Config) -> Result<Self> {
        Self::from_event_handler(
            Arc::new(Mutex::new(event_handler)),
            config.event_kinds(),
            config.fsevent_latency().as_secs_f64(),
        )
    }

    fn watch(&mut self, path: &Path, recursive_mode: RecursiveMode) -> Result<()> {
        self.watch_with(path, crate::WatchPathConfig::new(recursive_mode))
    }

    fn watch_with(&mut self, path: &Path, config: crate::WatchPathConfig) -> Result<()> {
        let user_data = config.user_data();
        self.watch_inner(path, config)
            .map_err(|err| err.set_user_data_opt(user_data))
    }

    fn unwatch(&mut self, path: &Path) -> Result<()> {
        self.unwatch_inner(path)
    }

    fn update_paths(&mut self, ops: Vec<PathOp>) -> crate::StdResult<(), crate::UpdatePathsError> {
        self.update_paths_inner(ops)
    }

    fn watched_paths(&self) -> Result<Vec<WatchedPath>> {
        // Unlike the channel-based backends, FSEvents keeps watch state on the watcher itself.
        // The runloop callback reads a separate map of watch information, so it does not
        // mutate or read this map concurrently.
        Ok(self
            .watches
            .iter()
            .map(|(_path, WatchEntry { info, .. })| {
                WatchedPath::new(
                    info.reported_path.clone(),
                    if info.is_recursive {
                        RecursiveMode::Recursive
                    } else {
                        RecursiveMode::NonRecursive
                    },
                )
            })
            .collect())
    }

    fn kind() -> crate::WatcherKind {
        crate::WatcherKind::Fsevent
    }
}

impl Drop for FsEventWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Resolve the nearest reachable ancestor through a Core Foundation file reference,
/// then append any missing path components.
///
/// Adapted from <https://docs.rs/fsevent-sys/4.1.0/src/fsevent_sys/core_foundation.rs.html#149-230>.
fn path_to_cfstring_ref(source: &Path) -> Option<cf::CFRetained<cf::CFString>> {
    let url = cf::CFURL::from_file_path(source)?;

    let mut placeholder = url.absolute_url()?;

    let imaginary = cf::CFMutableArray::empty();

    // These CFURL APIs accept null error outputs. We only need success/failure,
    // so avoid taking ownership of CFErrors during retries or URL conversion.
    while !unsafe { placeholder.resource_is_reachable(ptr::null_mut()) } {
        if let Some(child) = placeholder.last_path_component() {
            imaginary.insert(0, &*child);
        }

        placeholder = cf::CFURL::new_copy_deleting_last_path_component(None, Some(&placeholder))?;
    }

    let url =
        unsafe { cf::CFURL::new_file_reference_url(None, Some(&placeholder), ptr::null_mut()) }?;

    let mut placeholder =
        unsafe { cf::CFURL::new_file_path_url(None, Some(&url), ptr::null_mut()) }?;

    for component in imaginary {
        placeholder = cf::CFURL::new_copy_appending_path_component(
            None,
            Some(&placeholder),
            Some(&component),
            false,
        )?;
    }

    placeholder.file_system_path(cf::CFURLPathStyle::CFURLPOSIXPathStyle)
}


