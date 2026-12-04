//! Inotify watcher implementation for Android and FreeBSD 14.5+ in this vendored copy.
//!
//! The inotify API provides a mechanism for monitoring filesystem events.  Inotify can be used to
//! monitor individual files, or to monitor directories.  When a directory is monitored, inotify
//! will return events for the directory itself, and for files inside the directory.

use super::event::*;
use super::{
    Config, Error, ErrorKind, EventHandler, PathOp, RecursiveMode, Result, UpdatePathsError,
    WatchPathConfig, WatchedPath, Watcher,
};
use crate::paths::{WatchPath, absolute_path, reported_path};
use crate::walk::{
    WalkFailure,
    recursive::{
        WalkRoots, WatchMetadata, preserved_watch_roots, recursive_user_watch_ancestor, subtree,
        update_watch_user_data, watch_removal_paths,
    },
};
use crate::{BoundSender, Receiver, Sender, bounded, unbounded};
use inotify as inotify_sys;
use inotify_sys::{EventMask, Inotify, WatchDescriptor, WatchMask};
use notify_types::event::EventKindMask;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, hash_map::Entry};
use std::ffi::OsStr;
use std::fs::{Metadata, metadata, read_dir, symlink_metadata};
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

const INOTIFY: mio::Token = mio::Token(0);
const MESSAGE: mio::Token = mio::Token(1);

/// Flags for a single `inotify_add_watch` call, not event kinds. Never store them in
/// [`Watch::watch_mask`], which is merged into later adds for the same path.
const RESOLUTION_FLAGS: WatchMask = WatchMask::DONT_FOLLOW
    .union(WatchMask::MASK_ADD)
    .union(WatchMask::MASK_CREATE)
    .union(WatchMask::ONLYDIR);

/// Convert an EventKindMask to the corresponding inotify WatchMask.
///
/// Recursive watches always include CREATE and both move events to track new
/// subdirectories and remove watches on directories moved out of the tree.
///
/// MOVE_SELF is not included: only the path of a user watch requests it, like DELETE_SELF.
/// The parent of any other watched directory already reports its rename.
fn event_kind_mask_to_watch_mask(mask: EventKindMask, is_recursive: bool) -> WatchMask {
    let mut watch_mask = WatchMask::empty();

    if is_recursive {
        watch_mask |= WatchMask::CREATE | WatchMask::MOVED_FROM | WatchMask::MOVED_TO;
    }

    if mask.intersects(EventKindMask::CREATE) {
        watch_mask |= WatchMask::CREATE;
    }

    if mask.intersects(EventKindMask::REMOVE) {
        watch_mask |= WatchMask::DELETE;
    }

    if mask.intersects(EventKindMask::MODIFY_NAME) {
        watch_mask |= WatchMask::MOVED_FROM | WatchMask::MOVED_TO;
    }

    if mask.intersects(EventKindMask::MODIFY_DATA) {
        // Note: CLOSE_WRITE is intentionally NOT included here because it generates
        // Access(Close(Write)) events, not Modify events. Users who want CLOSE_WRITE
        // events should use ACCESS_CLOSE.
        watch_mask |= WatchMask::MODIFY;
    }

    if mask.intersects(EventKindMask::MODIFY_META) {
        watch_mask |= WatchMask::ATTRIB;
    }

    if mask.intersects(EventKindMask::ACCESS_OPEN) {
        watch_mask |= WatchMask::OPEN;
    }

    if mask.intersects(EventKindMask::ACCESS_CLOSE) {
        watch_mask |= WatchMask::CLOSE_WRITE;
    }

    if mask.intersects(EventKindMask::ACCESS_CLOSE_NOWRITE) {
        watch_mask |= WatchMask::CLOSE_NOWRITE;
    }

    watch_mask
}

// The EventLoop will set up a mio::Poll and use it to wait for the following:
//
// -  messages telling it what to do
//
// -  events telling it that something has happened on one of the watched files.

struct EventLoop {
    running: bool,
    poll: mio::Poll,
    event_loop_waker: Arc<mio::Waker>,
    event_loop_tx: Sender<EventLoopMsg>,
    event_loop_rx: Receiver<EventLoopMsg>,
    inotify: Option<Inotify>,
    event_handler: Box<dyn EventHandler>,
    /// Absolute path -> inotify descriptor and watch metadata.
    watches: HashMap<PathBuf, Watch>,
    /// The paths in `watches`, ordered so that removing a directory finds the watches below it
    /// without scanning every watch.
    watch_paths: BTreeSet<PathBuf>,
    /// Explicit non-dereferenced non-directory watches that recursive walks must skip.
    walk_barriers: HashSet<PathBuf>,
    /// inotify descriptor -> the paths in `watches` that use it, in the order they were added.
    /// Symlinks and hard links let several paths name one inode, and inotify returns the same
    /// descriptor for all of them.
    paths: HashMap<WatchDescriptor, Vec<PathBuf>>,
    /// The sources of the last rename, with the user watch that reports each of them.
    rename_events: Vec<(Option<PathBuf>, Event)>,
    /// Native events drained during registration, delivered after the watch reply.
    pending_events: Vec<inotify_sys::EventOwned>,
    follow_links: bool,
    event_kind_mask: EventKindMask,
}

struct Watch {
    watch_descriptor: WatchDescriptor,
    watch_mask: WatchMask,
    is_dir: bool,
    dereference: bool,
    metadata: WatchMetadata,
}

impl Watch {
    fn is_walk_barrier(&self) -> bool {
        self.metadata.is_user_watch && !self.dereference && !self.is_dir
    }
}

/// Watcher implementation based on inotify
#[derive(Debug)]
pub struct INotifyWatcher {
    channel: Sender<EventLoopMsg>,
    waker: Arc<mio::Waker>,
}

enum EventLoopMsg {
    AddWatch(WatchPath, WatchPathConfig, Sender<Result<()>>),
    RemoveWatch(PathBuf, Sender<Result<()>>),
    UpdatePaths(
        Vec<(PathOp, Result<PathBuf>)>,
        Sender<std::result::Result<(), UpdatePathsError>>,
    ),
    GetWatchedPaths(Sender<Vec<WatchedPath>>),
    Shutdown,
    Configure(Config, BoundSender<Result<bool>>),
}

#[inline]
fn watch_metadata(path: &Path, dereference: bool) -> std::io::Result<Metadata> {
    if dereference {
        metadata(path)
    } else {
        symlink_metadata(path)
    }
}

fn read_available_events<'a>(
    inotify: &mut Inotify,
    buffer: &'a mut [u8],
) -> std::io::Result<Option<inotify_sys::Events<'a>>> {
    match inotify.read_events(buffer) {
        Ok(events) => Ok(Some(events)),
        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(err) => Err(err),
    }
}

#[inline]
fn add_watch_by_event(
    path: &PathBuf,
    event: &inotify_sys::Event<&OsStr>,
    report_created: bool,
    watches: &HashMap<PathBuf, Watch>,
    add_watches: &mut Vec<(WatchPath, bool)>,
) {
    if event.mask.contains(EventMask::ISDIR)
        && let Some(parent_path) = path.parent()
        && let Some(watch) = watches.get(parent_path)
        && watch.metadata.is_recursive
    {
        let user_data = recursive_user_watch_ancestor(path, |ancestor| {
            watches.get(ancestor).map(|watch| &watch.metadata)
        })
        .and_then(|root| root.user_data);
        // Path spelling follows the immediate parent; user data follows the
        // recursive owner, which can be above a non-recursive user watch.
        add_watches.push((
            WatchPath::from_parts(
                path.to_owned(),
                reported_path(parent_path, &watch.metadata.reported_path, path),
                user_data,
            ),
            report_created,
        ));
    }
}

/// Returns the directories above `path` through the nearest recursive user watch, inclusive.
/// A nested recursive watch can follow links outside its own root independently of outer watches.
fn walked_ancestors(path: &Path, watches: &HashMap<PathBuf, Watch>) -> Vec<PathBuf> {
    let mut ancestors = Vec::new();
    for ancestor in path.ancestors().skip(1) {
        let Some(watch) = watches
            .get(ancestor)
            .filter(|watch| watch.metadata.is_recursive)
        else {
            break;
        };
        ancestors.push(ancestor.to_path_buf());
        if watch.metadata.is_user_watch && watch.metadata.user_is_recursive {
            break;
        }
    }
    ancestors
}

/// A path that an inotify event concerns.
struct EventTarget {
    /// The path that the event names, below the watched path or the watched path itself.
    path: PathBuf,
    /// `path` in the form of the user watch that covers it, or `None` when the event is not
    /// reported under `path`.
    event_path: Option<PathBuf>,
    /// The closest user watch that covers the watched path, needed only for rename pairing.
    user_watch: Option<PathBuf>,
    /// Whether the walk of a new directory at `path` reports the subdirectories that it finds.
    reports_subdirectories: bool,
    /// The user data of the watch that reports the event under `path`.
    user_data: Option<u64>,
}

/// Returns the paths that an event concerns, in the order of `paths`.
///
/// Symlinks, hard links and bind mounts let several paths share a descriptor. The event is
/// reported once for each closest user watch of the paths, under the last of its paths. A renamed
/// directory keeps its descriptor, and its new path is added last. A bind mount below a user
/// watch can mount the directory of the user watch a second time. The event is then reported
/// under the path of the user watch, because only that path requests `IN_DELETE_SELF`.
/// Descendants found while walking a newly created directory are reported by one path per
/// recursive user watch, including recursive coverage inherited by non-recursive watches.
fn event_targets(
    paths: &HashMap<WatchDescriptor, Vec<PathBuf>>,
    watches: &HashMap<PathBuf, Watch>,
    event: &inotify_sys::Event<&OsStr>,
) -> Vec<EventTarget> {
    let watched_paths = paths.get(&event.wd).map_or(&[][..], Vec::as_slice);
    let is_rename = event
        .mask
        .intersects(EventMask::MOVED_FROM | EventMask::MOVED_TO);
    // Most descriptors have one path. Only renames need its owner when there are no aliases
    // to deduplicate, so ordinary events avoid ancestor lookups and grouping allocations.
    let user_watches: Vec<_> = if watched_paths.len() > 1 || is_rename {
        watched_paths
            .iter()
            .map(|watched_path| {
                // A non-recursive user watch only covers its own path.
                watched_path.ancestors().find(|ancestor| {
                    watches.get(*ancestor).is_some_and(|watch| {
                        watch.metadata.is_user_watch
                            && (ancestor == watched_path || watch.metadata.user_is_recursive)
                    })
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut reporters = HashMap::new();
    if watched_paths.len() > 1 {
        for (index, &user_watch) in user_watches.iter().enumerate() {
            let reporter = reporters.entry(user_watch).or_insert(index);
            if user_watch != Some(watched_paths[*reporter].as_path()) {
                *reporter = index;
            }
        }
    }
    let mut targets: Vec<_> = watched_paths
        .iter()
        .enumerate()
        .map(|(index, watched_path)| {
            let watch = &watches[watched_path];
            let user_watch = user_watches.get(index).copied().flatten();
            // Only user watch roots request DELETE_SELF and MOVE_SELF. A shared descriptor
            // can receive events requested by another path, so check this path's own mask.
            // Recursive paths also request CREATE and move events for bookkeeping; the
            // configured event kinds filter those before delivery.
            let reported = (watched_paths.len() == 1 || reporters[&user_watch] == index)
                && EventMask::from_bits_truncate(watch.watch_mask.bits())
                    .contains(event.mask & (EventMask::DELETE_SELF | EventMask::MOVE_SELF));
            let path = match event.name {
                Some(name) => watched_path.join(name),
                None => watched_path.clone(),
            };
            let event_path =
                reported.then(|| reported_path(watched_path, &watch.metadata.reported_path, &path));
            EventTarget {
                path,
                event_path,
                user_watch: if is_rename {
                    user_watch.map(Path::to_path_buf)
                } else {
                    None
                },
                reports_subdirectories: false,
                user_data: watch.metadata.user_data,
            }
        })
        .collect();
    if event.mask.contains(EventMask::CREATE | EventMask::ISDIR) {
        if let [target] = targets.as_mut_slice() {
            target.reports_subdirectories = true;
        } else {
            // Several non-recursive watches can inherit coverage from the same recursive root.
            // Choose one reporter per recursive root for the descendants found by the walks,
            // preferring the path that already reports native events for that root.
            let mut subdirectory_reporters = HashMap::new();
            for (index, (watched_path, target)) in watched_paths.iter().zip(&targets).enumerate() {
                if target.event_path.is_none() {
                    continue;
                }
                if let Some(root) = watched_path.ancestors().find(|ancestor| {
                    watches.get(*ancestor).is_some_and(|watch| {
                        watch.metadata.is_user_watch && watch.metadata.user_is_recursive
                    })
                }) {
                    subdirectory_reporters
                        .insert(root, reporters.get(&Some(root)).copied().unwrap_or(index));
                }
            }
            for index in subdirectory_reporters.into_values() {
                targets[index].reports_subdirectories = true;
            }
        }
    }
    targets
}

/// Queue `path` for removal, if it is watched and `descriptor` still matches its watch.
#[inline]
fn queue_watch_removal(
    path: &Path,
    descriptor: Option<&WatchDescriptor>,
    watches: &HashMap<PathBuf, Watch>,
    remove_watches: &mut BTreeMap<PathBuf, WatchRemoval>,
    removal: WatchRemoval,
) {
    let watched = watches
        .get(path)
        .is_some_and(|watch| descriptor.is_none_or(|wd| &watch.watch_descriptor == wd));
    if watched {
        let pending = remove_watches.entry(path.to_owned()).or_insert(removal);
        *pending = (*pending).max(removal);
    }
}

/// Variant order is load-bearing: coalescing keeps the greater of two pending removals.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum WatchRemoval {
    /// The watch may still be installed, so remove it from inotify as well as local state.
    WithOsCall,
    /// The kernel removed the event's root descriptor, but descendant descriptors may still be
    /// installed if their filesystem objects survived, for example after being moved elsewhere.
    DescriptorAlreadyRemoved,
}

#[inline]
fn unmount_event(path: PathBuf) -> Event {
    Event::new(EventKind::Remove(RemoveKind::Other))
        .add_path(path)
        .set_info("unmount")
}

impl EventLoop {
    pub fn new(
        inotify: Inotify,
        event_handler: Box<dyn EventHandler>,
        config: &Config,
    ) -> Result<Self> {
        let (event_loop_tx, event_loop_rx) = unbounded::<EventLoopMsg>();
        let poll = mio::Poll::new()?;

        let event_loop_waker = Arc::new(mio::Waker::new(poll.registry(), MESSAGE)?);

        let inotify_fd = inotify.as_raw_fd();
        let mut evented_inotify = mio::unix::SourceFd(&inotify_fd);
        poll.registry()
            .register(&mut evented_inotify, INOTIFY, mio::Interest::READABLE)?;

        let event_loop = EventLoop {
            running: true,
            poll,
            event_loop_waker,
            event_loop_tx,
            event_loop_rx,
            inotify: Some(inotify),
            event_handler,
            watches: HashMap::new(),
            watch_paths: BTreeSet::new(),
            walk_barriers: HashSet::new(),
            paths: HashMap::new(),
            rename_events: Vec::new(),
            pending_events: Vec::new(),
            follow_links: config.follow_symlinks(),
            event_kind_mask: config.event_kinds(),
        };
        Ok(event_loop)
    }

    // Run the event loop.
    pub fn run(self) -> Result<()> {
        thread::Builder::new()
            .name("notify-rs inotify loop".to_string())
            .spawn(|| self.event_loop_thread())?;
        Ok(())
    }

    fn event_loop_thread(mut self) {
        let mut events = mio::Events::with_capacity(16);
        loop {
            // A registration may have emptied the kernel queue. Process its buffered events
            // before polling, even if there is no longer a readable notification.
            while !self.pending_events.is_empty() {
                self.handle_inotify();
            }
            // Wait for something to happen.
            match self.poll.poll(&mut events, None) {
                Err(ref e) if matches!(e.kind(), std::io::ErrorKind::Interrupted) => {
                    // System call was interrupted, we will retry
                    // TODO: Not covered by tests (to reproduce likely need to setup signal handlers)
                }
                Err(e) => {
                    self.event_handler.handle_event(Err(Error::io(e)));
                    break;
                }
                Ok(()) => {}
            }

            // Process whatever happened.
            for event in &events {
                self.handle_event(event);
            }

            // Stop, if we're done.
            if !self.running {
                break;
            }
        }
    }

    // Handle a single event.
    fn handle_event(&mut self, event: &mio::event::Event) {
        match event.token() {
            MESSAGE => {
                // The channel is readable - handle messages.
                self.handle_messages()
            }
            INOTIFY => {
                // inotify has something to tell us.
                self.handle_inotify()
            }
            _ => unreachable!(),
        }
    }

    fn handle_messages(&mut self) {
        while let Ok(msg) = self.event_loop_rx.try_recv() {
            match msg {
                EventLoopMsg::AddWatch(path, config, tx) => {
                    self.reply_then_deliver(tx, |worker| {
                        worker.add_watch(path, config, true, /*report_created*/ false)
                    });
                }
                EventLoopMsg::RemoveWatch(path, tx) => {
                    self.reply_then_deliver(tx, |worker| worker.unwatch(path));
                }
                EventLoopMsg::UpdatePaths(ops, tx) => {
                    // Buffer events so a bounded handler cannot block the batch reply.
                    let (events_tx, events_rx) = unbounded();
                    let event_handler =
                        std::mem::replace(&mut self.event_handler, Box::new(events_tx));
                    let mut ops = ops.into_iter();
                    let mut result = Ok(());
                    let mut applied = 0;
                    while let Some((op, path)) = ops.next() {
                        let operation = path.and_then(|absolute| match &op {
                            PathOp::Watch(requested, config) => self.add_watch(
                                WatchPath::from_parts(
                                    absolute,
                                    requested.clone(),
                                    config.user_data(),
                                ),
                                config.clone(),
                                /*watch_self*/ true,
                                /*report_created*/ false,
                            ),
                            PathOp::Unwatch(_) => self.unwatch(absolute),
                        });
                        if let Err(source) = operation {
                            result = Err(UpdatePathsError {
                                source,
                                origin: Some(op),
                                remaining: ops.map(|(op, _)| op).collect(),
                            });
                            break;
                        }
                        applied += 1;
                        // Drain events during large batches instead of overflowing the kernel queue.
                        if applied % 1024 == 0 {
                            self.handle_inotify();
                        }
                    }
                    self.handle_inotify();
                    self.event_handler = event_handler;
                    let _ = tx.send(result);
                    for event in events_rx.try_iter() {
                        self.event_handler.handle_event(event);
                    }
                }
                EventLoopMsg::GetWatchedPaths(tx) => {
                    let _ = tx.send(
                        self.watches
                            .iter()
                            .filter(|(_path, watch)| watch.metadata.is_user_watch)
                            .map(|(_path, watch)| {
                                WatchedPath::new(
                                    watch.metadata.reported_path.clone(),
                                    if watch.metadata.user_is_recursive {
                                        RecursiveMode::Recursive
                                    } else {
                                        RecursiveMode::NonRecursive
                                    },
                                )
                            })
                            .collect(),
                    );
                }
                EventLoopMsg::Shutdown => {
                    let _ = self.remove_all_watches();
                    if let Some(inotify) = self.inotify.take() {
                        let _ = inotify.close();
                    }
                    self.running = false;
                    break;
                }
                EventLoopMsg::Configure(config, tx) => {
                    self.configure_raw_mode(config, tx);
                }
            }
        }
    }

    fn reply_then_deliver(
        &mut self,
        reply: Sender<Result<()>>,
        operation: impl FnOnce(&mut Self) -> Result<()>,
    ) {
        // A bounded callback consumer may be waiting for the synchronous reply.
        let (events_tx, events_rx) = unbounded();
        let event_handler = std::mem::replace(&mut self.event_handler, Box::new(events_tx));
        let result = operation(self);
        self.event_handler = event_handler;
        let _ = reply.send(result);
        for event in events_rx.try_iter() {
            self.event_handler.handle_event(event);
        }
    }

    fn configure_raw_mode(&mut self, _config: Config, tx: BoundSender<Result<bool>>) {
        tx.send(Ok(false))
            .expect("configuration channel disconnected");
    }

    fn handle_inotify(&mut self) {
        let mut add_watches = Vec::new();
        let mut remove_watches = BTreeMap::new();
        let mut moved_paths = HashSet::new();
        let mut pending_events = std::mem::take(&mut self.pending_events);

        if let Some(ref mut inotify) = self.inotify {
            let mut buffer = [0; 1024];
            // Read all buffers available.
            loop {
                match read_available_events(inotify, &mut buffer) {
                    Ok(events) => {
                        let buffered_events = std::mem::take(&mut pending_events);
                        let buffered_events =
                            buffered_events.iter().map(|event| inotify_sys::Event {
                                wd: event.wd.clone(),
                                mask: event.mask,
                                cookie: event.cookie,
                                name: event.name.as_deref(),
                            });
                        let mut num_events = 0;
                        for event in buffered_events.chain(events.into_iter().flatten()) {
                            log::trace!("inotify event: {event:?}");

                            num_events += 1;
                            if event.mask.contains(EventMask::Q_OVERFLOW) {
                                let ev = Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan));
                                self.event_handler.handle_event(ev);
                            }

                            if event.mask.contains(EventMask::IGNORED) {
                                // The kernel sends IGNORED whenever it removes a descriptor,
                                // regardless of the configured mask. Every path that uses the
                                // descriptor lost its watch.
                                let removed =
                                    self.paths.get(&event.wd).cloned().unwrap_or_default();
                                for path in removed {
                                    queue_watch_removal(
                                        &path,
                                        None,
                                        &self.watches,
                                        &mut remove_watches,
                                        WatchRemoval::DescriptorAlreadyRemoved,
                                    );
                                }
                                continue;
                            }

                            let targets = event_targets(&self.paths, &self.watches, &event);
                            if targets.is_empty() {
                                log::debug!("inotify event with unknown descriptor: {event:?}");
                                continue;
                            }
                            let mut evs = Vec::new();
                            if event.mask.contains(EventMask::MOVED_FROM) {
                                self.rename_events.clear();
                            }
                            // A rename reports its source and its destination once for each user
                            // watch. A source and a destination that the same user watch reports
                            // form a pair. The other sources and destinations pair up in order.
                            let mut rename_sources = if event.mask.contains(EventMask::MOVED_TO)
                                && self.rename_events.first().and_then(|(_, e)| e.tracker())
                                    == Some(event.cookie as usize)
                            {
                                std::mem::take(&mut self.rename_events)
                            } else {
                                Vec::new()
                            };
                            // Without rename sources there are no pairs to form, so skip
                            // collecting destination watches.
                            let destination_watches: HashSet<_> = targets
                                .iter()
                                .filter(|target| {
                                    !rename_sources.is_empty() && target.event_path.is_some()
                                })
                                .map(|target| &target.user_watch)
                                .collect();

                            for target in &targets {
                                let EventTarget {
                                    path,
                                    event_path,
                                    user_watch,
                                    reports_subdirectories,
                                    user_data,
                                } = target;
                                if event.mask.contains(EventMask::MOVED_FROM) {
                                    queue_watch_removal(
                                        path,
                                        None,
                                        &self.watches,
                                        &mut remove_watches,
                                        WatchRemoval::WithOsCall,
                                    );
                                    if self.watches.contains_key(path) {
                                        moved_paths.insert(path.clone());
                                    }

                                    if let Some(event_path) = event_path {
                                        let event = Event::new(EventKind::Modify(
                                            ModifyKind::Name(RenameMode::From),
                                        ))
                                        .add_path(event_path.clone())
                                        .set_tracker(event.cookie as usize);

                                        self.rename_events
                                            .push((user_watch.clone(), event.clone()));

                                        evs.push(event);
                                    }
                                } else if event.mask.contains(EventMask::MOVED_TO)
                                    && let Some(event_path) = event_path
                                {
                                    evs.push(
                                        Event::new(EventKind::Modify(ModifyKind::Name(
                                            RenameMode::To,
                                        )))
                                        .set_tracker(event.cookie as usize)
                                        .add_path(event_path.clone()),
                                    );

                                    let source = rename_sources
                                        .iter()
                                        .position(|(watch, _)| watch == user_watch)
                                        .or_else(|| {
                                            rename_sources.iter().position(|(watch, _)| {
                                                !destination_watches.contains(&watch)
                                            })
                                        });
                                    if let Some(source) = source {
                                        let (_, rename_event) = rename_sources.remove(source);
                                        evs.push(
                                            Event::new(EventKind::Modify(ModifyKind::Name(
                                                RenameMode::Both,
                                            )))
                                            .set_tracker(event.cookie as usize)
                                            .add_some_path(rename_event.paths.first().cloned())
                                            .add_path(event_path.clone()),
                                        );
                                    }
                                    add_watch_by_event(
                                        path,
                                        &event,
                                        false,
                                        &self.watches,
                                        &mut add_watches,
                                    );
                                }
                                if event.mask.contains(EventMask::MOVE_SELF)
                                    && let Some(event_path) = event_path
                                {
                                    evs.push(
                                        Event::new(EventKind::Modify(ModifyKind::Name(
                                            RenameMode::From,
                                        )))
                                        .add_path(event_path.clone()),
                                    );
                                    // TODO stat the path and get to new path
                                    // - emit To and Both events
                                    // - change prefix for further events
                                }
                                if event.mask.contains(EventMask::CREATE)
                                    && let Some(event_path) = event_path
                                {
                                    evs.push(
                                        Event::new(EventKind::Create(
                                            if event.mask.contains(EventMask::ISDIR) {
                                                CreateKind::Folder
                                            } else {
                                                CreateKind::File
                                            },
                                        ))
                                        .add_path(event_path.clone()),
                                    );
                                    add_watch_by_event(
                                        path,
                                        &event,
                                        *reports_subdirectories,
                                        &self.watches,
                                        &mut add_watches,
                                    );
                                }
                                if event.mask.contains(EventMask::DELETE) {
                                    if let Some(event_path) = event_path {
                                        evs.push(
                                            Event::new(EventKind::Remove(
                                                if event.mask.contains(EventMask::ISDIR) {
                                                    RemoveKind::Folder
                                                } else {
                                                    RemoveKind::File
                                                },
                                            ))
                                            .add_path(event_path.clone()),
                                        );
                                    }
                                    queue_watch_removal(
                                        path,
                                        None,
                                        &self.watches,
                                        &mut remove_watches,
                                        WatchRemoval::WithOsCall,
                                    );
                                }
                                if event.mask.contains(EventMask::DELETE_SELF) {
                                    if let Some(event_path) = event_path {
                                        let remove_kind = match self.watches.get(path) {
                                            Some(watch) if watch.is_dir => RemoveKind::Folder,
                                            Some(_) => RemoveKind::File,
                                            None => RemoveKind::Other,
                                        };
                                        evs.push(
                                            Event::new(EventKind::Remove(remove_kind))
                                                .add_path(event_path.clone()),
                                        );
                                    }
                                    // Deleting a watched inode removes its watch in the kernel
                                    // and queues IGNORED, so calling inotify_rm_watch would
                                    // return EINVAL.
                                    queue_watch_removal(
                                        path,
                                        Some(&event.wd),
                                        &self.watches,
                                        &mut remove_watches,
                                        WatchRemoval::DescriptorAlreadyRemoved,
                                    );
                                }
                                if event.mask.contains(EventMask::UNMOUNT) {
                                    if let Some(event_path) = event_path {
                                        evs.push(unmount_event(event_path.clone()));
                                    }
                                    // The kernel has already removed this watch descriptor and
                                    // will emit IGNORED; clean up internal state without
                                    // inotify_rm_watch.
                                    // ref. https://www.man7.org/linux/man-pages/man7/inotify.7.html
                                    queue_watch_removal(
                                        path,
                                        Some(&event.wd),
                                        &self.watches,
                                        &mut remove_watches,
                                        WatchRemoval::DescriptorAlreadyRemoved,
                                    );
                                }
                                if let Some(event_path) = event_path {
                                    if event.mask.contains(EventMask::MODIFY) {
                                        evs.push(
                                            Event::new(EventKind::Modify(ModifyKind::Data(
                                                DataChange::Any,
                                            )))
                                            .add_path(event_path.clone()),
                                        );
                                    }
                                    if event.mask.contains(EventMask::CLOSE_WRITE) {
                                        evs.push(
                                            Event::new(EventKind::Access(AccessKind::Close(
                                                AccessMode::Write,
                                            )))
                                            .add_path(event_path.clone()),
                                        );
                                    }
                                    if event.mask.contains(EventMask::CLOSE_NOWRITE) {
                                        evs.push(
                                            Event::new(EventKind::Access(AccessKind::Close(
                                                AccessMode::Read,
                                            )))
                                            .add_path(event_path.clone()),
                                        );
                                    }
                                    if event.mask.contains(EventMask::ATTRIB) {
                                        evs.push(
                                            Event::new(EventKind::Modify(ModifyKind::Metadata(
                                                MetadataKind::Any,
                                            )))
                                            .add_path(event_path.clone()),
                                        );
                                    }
                                    if event.mask.contains(EventMask::OPEN) {
                                        evs.push(
                                            Event::new(EventKind::Access(AccessKind::Open(
                                                AccessMode::Any,
                                            )))
                                            .add_path(event_path.clone()),
                                        );
                                    }
                                }
                                // Always drain this target's events, even without a reported path,
                                // so they use its user data. Reuse the buffer for the next target.
                                for mut ev in evs.drain(..) {
                                    if self.event_kind_mask.matches(&ev.kind) {
                                        if let Some(user_data) = *user_data {
                                            ev = ev.set_user_data(user_data);
                                        }
                                        self.event_handler.handle_event(Ok(ev));
                                    }
                                }
                            }
                        }

                        // All events read. Break out.
                        if num_events == 0 {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        self.event_handler.handle_event(Err(Error::io(e)));
                        break;
                    }
                }
            }
        }

        // Moving a directory can leave dangling aliases of any of its descendants. Check all
        // shared descriptors with a path in a moved subtree. Unshared paths in those subtrees
        // are already covered by the recursive removals below.
        // Find descriptors through the affected subtrees, then check their aliases even when
        // those aliases lie outside the moved subtrees. Check each shared descriptor once.
        let mut checked_descriptors = HashSet::new();
        for moved in &moved_paths {
            for path in subtree(&self.watch_paths, moved) {
                let descriptor = &self.watches[path].watch_descriptor;
                let paths = &self.paths[descriptor];
                if paths.len() == 1 || !checked_descriptors.insert(descriptor) {
                    continue;
                }
                for path in paths {
                    let watch = &self.watches[path];
                    if !watch.metadata.is_user_watch
                        && watch_metadata(path, watch.dereference).is_err()
                    {
                        remove_watches
                            .entry(path.clone())
                            .or_insert(WatchRemoval::WithOsCall);
                    }
                }
            }
        }

        // An ancestor sorts before its descendants, so reverse order removes descendants first:
        // recursive ancestor cleanup then neither repeats syscalls for kernel-removed watches nor
        // drops the mapping for a live, moved-out descendant.
        for (path, removal) in remove_watches.into_iter().rev() {
            if !self.watches.contains_key(&path) {
                continue;
            }

            let result = match removal {
                WatchRemoval::WithOsCall => self.remove_watch(path, true),
                WatchRemoval::DescriptorAlreadyRemoved => {
                    self.remove_watch_without_root_os_call(path, true)
                }
            };
            if let Err(err) = result {
                log::warn!("Unable to remove the path from the watches: {err:?}");
            }
        }

        for (path, report_created) in add_watches {
            let config = WatchPathConfig::new(RecursiveMode::Recursive);
            if let Err(err) = self.add_watch(path, config, false, report_created) {
                match WalkFailure::of(&err.kind) {
                    WalkFailure::Skip => {}
                    WalkFailure::Report => self.event_handler.handle_event(Err(err)),
                    WalkFailure::Abort => {
                        self.event_handler.handle_event(Err(err));
                        break;
                    }
                }
            }
        }
    }

    /// Keep recursive registration from overflowing the kernel queue with its own access
    /// events. Buffer native events without calling a possibly bounded user handler or
    /// changing the watches while their directory walk is in progress.
    fn buffer_inotify_events(&mut self) -> Result<()> {
        if let Some(inotify) = self.inotify.as_mut() {
            let mut buffer = [0; 4096];
            loop {
                match read_available_events(inotify, &mut buffer) {
                    Ok(Some(events)) => {
                        self.pending_events
                            .extend(events.map(|event| event.to_owned()));
                    }
                    Ok(None) => break,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(Error::io(err)),
                }
            }
        }
        Ok(())
    }

    fn add_watch(
        &mut self,
        path: WatchPath,
        config: WatchPathConfig,
        watch_self: bool,
        report_created: bool,
    ) -> Result<()> {
        let is_recursive = config.recursive_mode().is_recursive();
        let user_data = WatchMetadata::user_data_for(
            &path,
            watch_self,
            self.watches
                .get(&path.absolute)
                .map(|watch| &watch.metadata),
        );
        // a recursive watch has to resolve the path before it can walk it
        let dereference = config.dereference_symlinks() || is_recursive;
        // add_single_watch validates new paths after registration; no preliminary stat is needed.
        if watch_self && !is_recursive && !self.watches.contains_key(&path.absolute) {
            return self.add_single_watch(
                path,
                /*is_recursive*/ false,
                dereference,
                /*watch_self*/ true,
            );
        }
        let path_is_dir = watch_metadata(&path.absolute, dereference)
            .map_err(|err| {
                Error::io_watch(err)
                    .add_path(path.requested.clone())
                    .set_user_data_opt(user_data)
            })?
            .is_dir();
        let requested_is_recursive = is_recursive && path_is_dir;
        if !watch_self && !requested_is_recursive {
            // This is an automatic directory addition, not an explicit file watch.
            // The entry may no longer be a directory by the time we process its event.
            return Ok(());
        }
        if watch_self {
            if let Some(watch) = self
                .watches
                .get(&path.absolute)
                .filter(|watch| watch.metadata.is_user_watch)
            {
                if watch.metadata.user_is_recursive == requested_is_recursive
                    && watch.metadata.reported_path == path.requested
                    && watch.dereference == dereference
                {
                    // The same request again keeps the watches it finds in place. Adding the root
                    // again returns its descriptor, unless the path now names another inode, as
                    // it does after a log rotation. The walk below then adds the directories
                    // that an earlier walk could not watch.
                    let descriptor = watch.watch_descriptor.clone();
                    let user_data_changed = watch.metadata.user_data != path.user_data;
                    self.add_single_watch(path.clone(), requested_is_recursive, dereference, true)?;
                    if !requested_is_recursive {
                        return Ok(());
                    }
                    if self.watches[&path.absolute].watch_descriptor != descriptor {
                        // The watches below the root still observe the tree of the old inode.
                        self.remove_watch(path.absolute.clone(), false)?;
                    } else if user_data_changed {
                        let preserved_roots = preserved_watch_roots(
                            &path.absolute,
                            false,
                            self.watches
                                .iter()
                                .map(|(path, watch)| (path, &watch.metadata)),
                        );
                        update_watch_user_data(
                            &path.absolute,
                            requested_is_recursive,
                            path.user_data,
                            &preserved_roots,
                            self.watches
                                .iter_mut()
                                .map(|(path, watch)| (path, &mut watch.metadata)),
                        );
                    }
                } else {
                    // Rewatching an explicit user watch replaces its requested mode and reported
                    // path instead of merging with the previous metadata. If the current entry
                    // also carries recursive coverage from an ancestor, remember that ancestor
                    // before removal so we can rebuild that inherited coverage below.
                    let inherited_recursive_root =
                        if !requested_is_recursive && path_is_dir && watch.metadata.is_recursive {
                            recursive_user_watch_ancestor(&path.absolute, |ancestor| {
                                self.watches.get(ancestor).map(|watch| &watch.metadata)
                            })
                        } else {
                            None
                        };
                    let replaced_path = path.absolute.clone();
                    self.remove_watch(replaced_path.clone(), false)?;

                    if let Some(root) = inherited_recursive_root {
                        // Removing a directory watch removes its recursively inherited children
                        // too. Re-add them as non-user watches so the ancestor recursive watch
                        // still covers this subtree after the user watch is replaced.
                        self.add_inherited_watches(replaced_path, root)?;
                    }
                }
            } else if self.watches.get(&path.absolute).is_some_and(|watch| {
                !dereference && !path_is_dir && watch.is_dir && watch.metadata.is_recursive
            }) {
                // A recursive walk already followed this link. Remove its inherited subtree before
                // replacing the root with an explicit watch on the link itself.
                self.remove_watch(path.absolute.clone(), false)?;
            }
        }

        // If the watch is not recursive, or if we determine (by stat'ing the path to get its
        // metadata) that the watched path is not a directory, add a single path watch.
        if !requested_is_recursive {
            return self.add_single_watch(path, false, dereference, true);
        }

        let barriers = self.walk_barriers.clone();
        // The walk of a new directory starts below the recursive watch that covers it. A link
        // back to a directory above it is a loop, as it is in a walk of the whole watch.
        let above = if watch_self {
            Vec::new()
        } else {
            walked_ancestors(&path.absolute, &self.watches)
        };
        let entries = walk_dirs(
            path.absolute.clone(),
            path.clone(),
            self.follow_links,
            &barriers,
            above,
        );

        self.add_watches_for_paths(
            path,
            entries,
            is_recursive,
            dereference,
            watch_self,
            report_created,
        )
    }

    /// Watches the directories at and below `path` for `root`, the recursive user watch above it.
    fn add_inherited_watches(&mut self, path: PathBuf, root: WatchPath) -> Result<()> {
        let barriers = self.walk_barriers.clone();
        let entries = walk_dirs(
            path.clone(),
            root.clone(),
            self.follow_links,
            &barriers,
            walked_ancestors(&path, &self.watches),
        );
        self.add_watches_for_paths(
            root, entries, true, true, false, /*report_created*/ false,
        )
    }

    fn add_watches_for_paths<I>(
        &mut self,
        root: WatchPath,
        paths: I,
        is_recursive: bool,
        dereference: bool,
        mut watch_self: bool,
        report_created: bool,
    ) -> Result<()>
    where
        I: IntoIterator<Item = crate::StdResult<WatchPath, (PathBuf, Error)>>,
    {
        let mut last_failed = None;
        let mut roots = WalkRoots::new(root);

        // For a CREATE-triggered walk, the first entry is the root whose event was already delivered.
        // Only directories are recovered: files created before their parent's watch remain unreported.
        // A child created after its parent was watched can also have a queued native CREATE, so
        // synthesized events may duplicate native ones.
        for (index, path) in paths.into_iter().enumerate() {
            let mut created_path = None;
            let path = match path {
                Ok(path) => {
                    let existing = self
                        .watches
                        .get(&path.absolute)
                        .map(|watch| &watch.metadata);
                    let report_entry = report_created && index > 0 && existing.is_none();
                    let path = roots.entry(path.absolute, existing);
                    created_path = report_entry.then(|| (path.requested.clone(), path.user_data));
                    Ok(path)
                }
                Err((absolute, err)) => {
                    let existing = self.watches.get(&absolute).map(|watch| &watch.metadata);
                    let path = roots.entry(absolute, existing);
                    let user_data = WatchMetadata::user_data_for(&path, watch_self, existing);
                    Err(err.set_user_data_opt(user_data))
                }
            };
            // entries below the root were reached by following links, so they observe what they
            // resolved to
            let entry_dereference = if watch_self { dereference } else { true };
            // A path the walk could not reach fails the same way one it could not watch does.
            match path.and_then(|path| {
                self.add_single_watch(path, is_recursive, entry_dereference, watch_self)
            }) {
                Ok(()) => {
                    last_failed = None;
                    if let Some((path, user_data)) = created_path {
                        let mut event =
                            Event::new(EventKind::Create(CreateKind::Folder)).add_path(path);
                        if let Some(user_data) = user_data {
                            event = event.set_user_data(user_data);
                        }
                        if self.event_kind_mask.matches(&event.kind) {
                            self.event_handler.handle_event(Ok(event));
                        }
                    }
                }
                // The requested path itself failing is the caller's problem.
                Err(err) if watch_self => return Err(err),
                // A directory that cannot be read cannot be watched either, and the walk reports
                // it right after the directory itself. Report the pair once. Errors that name no
                // path are never the same failure twice, so they stay out of this.
                Err(err) if last_failed.is_some() && last_failed.as_ref() == err.paths.first() => {}
                Err(err) => {
                    last_failed = err.paths.first().cloned();
                    match WalkFailure::of(&err.kind) {
                        WalkFailure::Skip => {}
                        WalkFailure::Report => self.event_handler.handle_event(Err(err)),
                        WalkFailure::Abort => return Err(err),
                    }
                }
            }
            watch_self = false;
            if (index + 1) % 1024 == 0 {
                self.buffer_inotify_events()?;
            }
        }

        Ok(())
    }

    fn add_single_watch(
        &mut self,
        path: WatchPath,
        is_recursive: bool,
        requested_dereference: bool,
        watch_self: bool,
    ) -> Result<()> {
        // Build watch mask from configured event kinds for kernel-level filtering
        let mut watchmask = event_kind_mask_to_watch_mask(self.event_kind_mask, is_recursive);

        if watch_self {
            watchmask.insert(WatchMask::DELETE_SELF);
            watchmask.insert(WatchMask::MOVE_SELF);
        }

        let existing_watch = self.watches.get(&path.absolute);
        let user_data = WatchMetadata::user_data_for(
            &path,
            watch_self,
            existing_watch.map(|watch| &watch.metadata),
        );
        // an explicit watch decides for its own path, a walk must not overrule it #255
        let dereference = if watch_self {
            requested_dereference
        } else {
            existing_watch
                .filter(|watch| watch.metadata.is_user_watch)
                .map_or(requested_dereference, |watch| watch.dereference)
        };
        let previous_descriptor = existing_watch.map(|watch| watch.watch_descriptor.clone());

        if let Some(watch) = existing_watch {
            watchmask.insert(watch.watch_mask);
        }
        // A new spelling may resolve to an inode already watched under another path.
        // Never overwrite that descriptor's mask; each path still has its own mask below.
        let mut add_mask = watchmask | WatchMask::MASK_ADD;
        if !dereference {
            add_mask.insert(WatchMask::DONT_FOLLOW);
        }

        if let Some(ref mut inotify) = self.inotify {
            log::trace!("adding inotify watch: {}", path.absolute.display());

            let (watch_result, directory_verified) = if !is_recursive && existing_watch.is_none() {
                // ONLYDIR classifies the watched inode without a second pathname lookup.
                match inotify
                    .watches()
                    .add(&path.absolute, add_mask | WatchMask::ONLYDIR)
                {
                    Ok(watch) => (Ok(watch), true),
                    Err(error) if error.raw_os_error() == Some(libc::ENOTDIR) => {
                        (inotify.watches().add(&path.absolute, add_mask), false)
                    }
                    Err(error) => (Err(error), false),
                }
            } else {
                (inotify.watches().add(&path.absolute, add_mask), false)
            };

            match watch_result {
                Err(e) => {
                    Err(if e.raw_os_error() == Some(libc::ENOSPC) {
                        // do not report inotify limits as "no more space" on linux #266
                        Error::new(ErrorKind::MaxFilesWatch)
                    } else if e.kind() == std::io::ErrorKind::NotFound {
                        Error::new(ErrorKind::PathNotFound)
                    } else {
                        Error::io(e)
                    }
                    .add_path(path.requested)
                    .set_user_data_opt(user_data))
                }
                Ok(w) => {
                    debug_assert!(!watchmask.intersects(RESOLUTION_FLAGS));
                    let is_dir = if directory_verified {
                        true
                    } else {
                        match watch_metadata(&path.absolute, dereference) {
                            Ok(metadata) => metadata.is_dir(),
                            Err(e) => {
                                // A failed stat does not invalidate an existing alias's watch.
                                // Only roll back a descriptor that has no registered owner.
                                if !self.paths.contains_key(&w) {
                                    let _ = inotify.watches().remove(w);
                                }
                                return Err(Error::io_watch(e)
                                    .add_path(path.requested)
                                    .set_user_data_opt(user_data));
                            }
                        }
                    };
                    let metadata = WatchMetadata::new(
                        &path,
                        is_recursive,
                        watch_self,
                        existing_watch.map(|watch| &watch.metadata),
                    );

                    self.insert_watch(
                        path.absolute,
                        Watch {
                            watch_descriptor: w.clone(),
                            watch_mask: watchmask,
                            is_dir,
                            dereference,
                            metadata,
                        },
                    );
                    // re-resolving a path can land on a different inode, so release the old
                    // descriptor or it keeps reporting under this path. A walk that followed the
                    // link can still use the old descriptor #255.
                    if let Some(previous) = previous_descriptor.filter(|previous| *previous != w) {
                        self.release_descriptors([previous]);
                    }
                    Ok(())
                }
            }
        } else {
            Ok(())
        }
    }

    /// Removes the user watch of `path`.
    ///
    /// A recursive watch above `path` covers it again, as it did before the user watched `path`.
    fn unwatch(&mut self, path: PathBuf) -> Result<()> {
        let Some(watch) = self
            .watches
            .get(&path)
            .filter(|watch| watch.metadata.is_user_watch)
        else {
            // A watch that a recursive walk added is part of the recursive watch above it.
            return Err(Error::watch_not_found().add_path(path));
        };
        let is_walked = watch.metadata.is_recursive;
        // The walk of a recursive watch enters a directory, and a link to a directory only when
        // the watcher follows links. Anything else has no watch of its own in a recursive watch.
        let is_entered = if watch.is_dir {
            self.follow_links
                || !watch.dereference
                || !symlink_metadata(&path).is_ok_and(|metadata| metadata.is_symlink())
        } else {
            // A watch that resolved its path found no directory there.
            !watch.dereference
                && self.follow_links
                && metadata(&path).is_ok_and(|metadata| metadata.is_dir())
        };
        // A recursive watch covers `path` when it watches the parent, as it does for a new entry.
        let root = path
            .parent()
            .filter(|_| is_entered)
            .and_then(|parent| self.watches.get(parent))
            .filter(|parent| parent.metadata.is_recursive)
            .and_then(|_| {
                recursive_user_watch_ancestor(&path, |ancestor| {
                    self.watches.get(ancestor).map(|watch| &watch.metadata)
                })
            });
        let Some(root) = root else {
            return self.remove_watch(path, false);
        };
        if !is_walked {
            // Nothing at `path` belongs to the recursive watch yet, so its walk continues here.
            self.remove_watch(path.clone(), false)?;
            if let Err(err) = self.add_inherited_watches(path, root) {
                // The user watch is gone. The error concerns the recursive watch above it.
                self.event_handler.handle_event(Err(err));
            }
            return Ok(());
        }

        let (owned, _) = watch_removal_paths(
            false,
            subtree(&self.watch_paths, &path)
                .filter(|below| **below != path)
                .map(|below| (below, &self.watches[below].metadata)),
        );
        // The walk of `path` followed the links to the directories above it. To the walk of the
        // recursive watch, which passes through those directories, such a link is a loop. A link
        // shares the descriptor of the directory that it leads to.
        let above: HashSet<_> = walked_ancestors(&path, &self.watches)
            .iter()
            .map(|dir| &self.watches[dir].watch_descriptor)
            .collect();
        let loops: Vec<_> = owned
            .iter()
            .chain([&path])
            .filter(|link| {
                above.contains(&self.watches[*link].watch_descriptor)
                    && symlink_metadata(link).is_ok_and(|metadata| metadata.is_symlink())
            })
            .cloned()
            .collect();
        for link in loops {
            if self.watches.contains_key(&link) {
                self.remove_watch(link, false)?;
            }
        }
        // The remaining descriptors stay, because adding them again can fail, and only what they
        // report changes.
        for owned in owned.into_iter().chain([path]) {
            if let Some(watch) = self.watches.get_mut(&owned) {
                // Only the path of a user watch reports its own removal and rename.
                watch
                    .watch_mask
                    .remove(WatchMask::DELETE_SELF | WatchMask::MOVE_SELF);
                watch.metadata.inherit(&root, owned);
            }
        }
        Ok(())
    }

    fn remove_watch(&mut self, path: PathBuf, remove_recursive: bool) -> Result<()> {
        let watch = self
            .remove_watch_entries([path.clone()])
            .pop()
            .ok_or_else(|| Error::watch_not_found().add_path(path.clone()))?;
        log::trace!("removing inotify watch for {path:?}, remove_recursive: {remove_recursive:?}");

        let mut removed_descriptors = vec![watch.watch_descriptor];
        if watch.metadata.is_recursive || remove_recursive {
            let (remove_list, reset_list) = watch_removal_paths(
                remove_recursive,
                subtree(&self.watch_paths, &path).map(|path| (path, &self.watches[path].metadata)),
            );
            removed_descriptors.extend(
                self.remove_watch_entries(remove_list)
                    .into_iter()
                    .map(|watch| watch.watch_descriptor),
            );
            for path in reset_list {
                if let Some(watch) = self.watches.get_mut(&path) {
                    watch.metadata.is_recursive = watch.metadata.user_is_recursive;
                }
            }
        }

        self.release_descriptors(removed_descriptors);
        Ok(())
    }

    /// Removes the descriptors that no path in `watches` uses any more.
    fn release_descriptors<I>(&mut self, descriptors: I)
    where
        I: IntoIterator<Item = WatchDescriptor>,
    {
        let descriptors: HashSet<_> = descriptors.into_iter().collect();
        for descriptor in descriptors {
            if self.paths.contains_key(&descriptor) {
                continue;
            }

            if let Some(ref mut inotify) = self.inotify {
                Self::remove_single_descriptor(&mut inotify.watches(), descriptor);
            }
        }
    }

    /// Remove a root watch after the kernel has already invalidated its descriptor.
    ///
    /// Only the root skips `inotify_rm_watch`. Recursive descendants are removed individually
    /// because their filesystem objects—and therefore their descriptors—may still be live.
    fn remove_watch_without_root_os_call(
        &mut self,
        path: PathBuf,
        remove_recursive: bool,
    ) -> Result<()> {
        match self.remove_watch_entries([path.clone()]).pop() {
            None => return Err(Error::watch_not_found().add_path(path)),
            Some(watch) => {
                if watch.metadata.is_recursive || remove_recursive {
                    let (remove_list, reset_list) = watch_removal_paths(
                        remove_recursive,
                        subtree(&self.watch_paths, &path)
                            .map(|path| (path, &self.watches[path].metadata)),
                    );
                    let removed_descriptors: Vec<_> = self
                        .remove_watch_entries(remove_list)
                        .into_iter()
                        .map(|watch| watch.watch_descriptor)
                        .collect();
                    // The kernel removing the root does not prove that the descriptor of a
                    // descendant was removed, for example if the descendant was moved elsewhere.
                    // A path outside the root can also share the descriptor through a symlink,
                    // so only descriptors that no remaining path uses are removed.
                    self.release_descriptors(removed_descriptors);
                    for p in reset_list {
                        if let Some(watch) = self.watches.get_mut(&p) {
                            watch.metadata.is_recursive = watch.metadata.user_is_recursive;
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Inserts the watch of `path`, making it the last path of its descriptor.
    ///
    /// A path that is added again keeps its place if its descriptor did not change. Moving it
    /// would scan the paths of the descriptor, and a walk that adds thousands of links to one
    /// directory again would take quadratic time.
    fn insert_watch(&mut self, path: PathBuf, watch: Watch) {
        let is_barrier = watch.is_walk_barrier();
        let descriptor = watch.watch_descriptor.clone();
        let previous = self.watches.insert(path.clone(), watch);
        if is_barrier {
            self.walk_barriers.insert(path.clone());
        } else if previous.is_some() {
            self.walk_barriers.remove(&path);
        }
        match previous {
            Some(previous) if previous.watch_descriptor == descriptor => return,
            Some(previous) => self.forget_paths([(previous.watch_descriptor, path.clone())]),
            None => {
                self.watch_paths.insert(path.clone());
            }
        }
        // Most descriptors have one path, and `Vec::push` reserves room for four.
        self.paths
            .entry(descriptor)
            .or_insert_with(|| Vec::with_capacity(1))
            .push(path);
    }

    /// Removes the watches of `paths`, and removes each path from the paths of its descriptor.
    fn remove_watch_entries<I>(&mut self, paths: I) -> Vec<Watch>
    where
        I: IntoIterator<Item = PathBuf>,
    {
        let mut removed = Vec::new();
        let mut forgotten = Vec::new();
        for path in paths {
            if let Some(watch) = self.watches.remove(&path) {
                self.watch_paths.remove(&path);
                if watch.is_walk_barrier() {
                    self.walk_barriers.remove(&path);
                }
                forgotten.push((watch.watch_descriptor.clone(), path));
                removed.push(watch);
            }
        }
        self.forget_paths(forgotten);
        debug_assert_eq!(self.watch_paths.len(), self.watches.len());
        removed
    }

    fn forget_paths<I>(&mut self, forgotten: I)
    where
        I: IntoIterator<Item = (WatchDescriptor, PathBuf)>,
    {
        // Thousands of symlinks can lead to one directory. Removing its paths one at a time
        // would scan the paths of the descriptor once for each removed path.
        let mut by_descriptor: HashMap<WatchDescriptor, HashSet<PathBuf>> = HashMap::new();
        for (descriptor, path) in forgotten {
            if let Entry::Occupied(entry) = self.paths.entry(descriptor) {
                if entry.get().len() == 1 {
                    // The forgotten path is the descriptor's only owner. Avoid allocating
                    // and hashing a set of paths when there are no aliases to filter.
                    debug_assert_eq!(entry.get()[0], path);
                    entry.remove();
                } else {
                    by_descriptor
                        .entry(entry.key().clone())
                        .or_default()
                        .insert(path);
                }
            }
        }
        for (descriptor, forgotten) in by_descriptor {
            if let Some(paths) = self.paths.get_mut(&descriptor) {
                paths.retain(|path| !forgotten.contains(path));
                if paths.is_empty() {
                    self.paths.remove(&descriptor);
                }
            }
        }
    }

    /// Remove a descriptor while tolerating the deletion race documented by inotify.
    ///
    /// Linux may invalidate a watch before its queued deletion event is handled. In that case
    /// `inotify_rm_watch` returns EINVAL, but the requested end state has already been reached.
    /// Other errors indicate an unexpected descriptor or inotify-instance failure and stay visible.
    fn remove_single_descriptor(watches: &mut inotify::Watches, wd: WatchDescriptor) {
        if let Err(err) = watches.remove(wd) {
            if err.raw_os_error() == Some(libc::EINVAL) {
                log::trace!("watch descriptor was already removed from inotify: {err:?}");
            } else {
                log::warn!("unable to remove watch descriptor from inotify: {err:?}");
            }
        }
    }

    fn remove_all_watches(&mut self) -> Result<()> {
        if let Some(ref mut inotify) = self.inotify {
            let mut inotify_watches = inotify.watches();
            for (w, paths) in &self.paths {
                inotify_watches
                    .remove(w.clone())
                    .map_err(|e| Error::io(e).add_path(paths[0].clone()))?;
            }
            self.watches.clear();
            self.watch_paths.clear();
            self.walk_barriers.clear();
            self.paths.clear();
        }
        Ok(())
    }
}

/// Yields the directories to watch below `from`, and the errors that hid part of the tree.
///
/// Each directory is named the way `root` was asked for, and `barriers` are the paths the walk
/// must not descend into. Dropping the walk's errors would leave whole subtrees unwatched with
/// nothing to notice, the same silence a failed watch used to cause. `above` contains the
/// directories above `from` that a walk of the recursive watch passed through to reach `from`.
fn walk_dirs(
    from: PathBuf,
    root: WatchPath,
    follow_links: bool,
    barriers: &HashSet<PathBuf>,
    above: Vec<PathBuf>,
) -> impl Iterator<Item = crate::StdResult<WatchPath, (PathBuf, Error)>> {
    enum Step {
        Visit(WatchPath),
        Read(WatchPath),
        Leave,
        Error(PathBuf, Error),
    }

    let mut pending = vec![Step::Visit(root.child(from))];
    let mut ancestors = Vec::new();
    // Most walks find no link, so the walk only calls `stat` on the directories in `above` when
    // it finds the first link.
    let mut above_identities: Option<Vec<(u64, u64)>> = None;

    std::iter::from_fn(move || {
        loop {
            match pending.pop()? {
                Step::Visit(path) => {
                    // Exclude links before resolving them: resolution errors may not name the link.
                    if barriers.contains(&path.absolute) {
                        continue;
                    }
                    // Recheck descendant types after enumeration. The root that a user asked
                    // for is always followed; a root below a recursive watch is one of its entries.
                    let mut metadata = match symlink_metadata(&path.absolute) {
                        Ok(metadata) => metadata,
                        Err(err) => {
                            return Some(Err((
                                path.absolute,
                                Error::io_watch(err).add_path(path.requested),
                            )));
                        }
                    };
                    let is_symlink = metadata.file_type().is_symlink();
                    if is_symlink && (follow_links || (ancestors.is_empty() && above.is_empty())) {
                        metadata = match std::fs::metadata(&path.absolute) {
                            Ok(metadata) => metadata,
                            Err(err) => {
                                return Some(Err((
                                    path.absolute,
                                    Error::io_watch(err).add_path(path.requested),
                                )));
                            }
                        };
                    }
                    if !metadata.is_dir() {
                        continue;
                    }
                    let identity = (metadata.dev(), metadata.ino());
                    // A bind mount can share an ancestor's inode without forming a symlink loop.
                    if is_symlink
                        && (ancestors.contains(&identity)
                            || above_identities
                                .get_or_insert_with(|| {
                                    above
                                        .iter()
                                        .filter_map(|path| std::fs::metadata(path).ok())
                                        .map(|metadata| (metadata.dev(), metadata.ino()))
                                        .collect()
                                })
                                .contains(&identity))
                    {
                        return Some(Err((
                            path.absolute,
                            Error::generic("symbolic link loop").add_path(path.requested),
                        )));
                    }
                    ancestors.push(identity);
                    pending.push(Step::Leave);
                    // Yield the directory before reading its contents so its watch is installed first.
                    pending.push(Step::Read(path.clone()));
                    return Some(Ok(path));
                }
                Step::Read(path) => {
                    let entries = match read_dir(&path.absolute) {
                        Ok(entries) => entries,
                        Err(err) => {
                            return Some(Err((
                                path.absolute,
                                Error::io_watch(err).add_path(path.requested),
                            )));
                        }
                    };
                    let start = pending.len();
                    // Buffer paths, not directory handles, so deep trees do not exhaust descriptors.
                    for entry in entries {
                        let entry = match entry {
                            Ok(entry) => entry,
                            Err(err) => {
                                pending.push(Step::Error(
                                    path.absolute.clone(),
                                    Error::io_watch(err).add_path(path.requested.clone()),
                                ));
                                continue;
                            }
                        };
                        let absolute = entry.path();
                        if barriers.contains(&absolute) {
                            continue;
                        }
                        match entry.file_type() {
                            Ok(kind) if kind.is_dir() || (follow_links && kind.is_symlink()) => {
                                pending.push(Step::Visit(root.child(absolute)));
                            }
                            Ok(_) => {}
                            Err(err) => {
                                let path = root.child(absolute);
                                pending.push(Step::Error(
                                    path.absolute,
                                    Error::io_watch(err).add_path(path.requested),
                                ));
                            }
                        }
                    }
                    pending[start..].reverse();
                }
                Step::Leave => {
                    ancestors.pop();
                }
                Step::Error(absolute, err) => return Some(Err((absolute, err))),
            }
        }
    })
}

impl INotifyWatcher {
    fn from_event_handler(event_handler: Box<dyn EventHandler>, config: &Config) -> Result<Self> {
        let inotify = Inotify::init()?;
        let event_loop = EventLoop::new(inotify, event_handler, config)?;
        let channel = event_loop.event_loop_tx.clone();
        let waker = event_loop.event_loop_waker.clone();
        event_loop.run()?;
        Ok(INotifyWatcher { channel, waker })
    }

    fn watch_inner(&mut self, path: &Path, config: WatchPathConfig) -> Result<()> {
        let pb = WatchPath::new(path, config.user_data())?;
        let (tx, rx) = unbounded();
        let msg = EventLoopMsg::AddWatch(pb, config, tx);

        self.channel.send(msg)?;
        self.waker.wake()?;
        rx.recv().map_err(Error::from)?
    }

    fn unwatch_inner(&mut self, path: &Path) -> Result<()> {
        let pb = absolute_path(path)?;
        let (tx, rx) = unbounded();
        let msg = EventLoopMsg::RemoveWatch(pb, tx);

        self.channel.send(msg)?;
        self.waker.wake()?;
        rx.recv().map_err(Error::from)?
    }

    fn watched_paths_inner(&self) -> Result<Vec<WatchedPath>> {
        let (tx, rx) = unbounded();
        self.channel.send(EventLoopMsg::GetWatchedPaths(tx))?;
        self.waker.wake()?;
        rx.recv().map_err(Error::from)
    }
}

impl Watcher for INotifyWatcher {
    /// Create a new watcher.
    fn new<F: EventHandler>(event_handler: F, config: Config) -> Result<Self> {
        Self::from_event_handler(Box::new(event_handler), &config)
    }

    fn watch(&mut self, path: &Path, recursive_mode: RecursiveMode) -> Result<()> {
        self.watch_with(path, WatchPathConfig::new(recursive_mode))
    }

    fn watch_with(&mut self, path: &Path, config: WatchPathConfig) -> Result<()> {
        let user_data = config.user_data();
        self.watch_inner(path, config)
            .map_err(|err| err.set_user_data_opt(user_data))
    }

    fn unwatch(&mut self, path: &Path) -> Result<()> {
        self.unwatch_inner(path)
    }

    fn update_paths(&mut self, ops: Vec<PathOp>) -> std::result::Result<(), UpdatePathsError> {
        // Resolve relative paths on the caller, as watch() and unwatch() do.
        let prepared = ops
            .iter()
            .map(|op| {
                let copy = match op {
                    PathOp::Watch(path, config) => PathOp::Watch(path.clone(), config.clone()),
                    PathOp::Unwatch(path) => PathOp::Unwatch(path.clone()),
                };
                (copy, absolute_path(op.as_path()))
            })
            .collect();
        let (tx, rx) = unbounded();
        self.channel
            .send(EventLoopMsg::UpdatePaths(prepared, tx))
            .map_err(|source| UpdatePathsError {
                source: Error::from(source),
                origin: None,
                remaining: ops,
            })?;
        self.waker
            .wake()
            .map_err(Error::from)
            .and_then(|()| rx.recv().map_err(Error::from))
            .map_err(|source| UpdatePathsError {
                source,
                origin: None,
                // The batch was enqueued; the applied prefix is unknown without its reply.
                remaining: Vec::new(),
            })?
            .map_err(UpdatePathsError::with_origin_user_data)
    }

    fn configure(&mut self, config: Config) -> Result<bool> {
        let (tx, rx) = bounded(1);
        self.channel.send(EventLoopMsg::Configure(config, tx))?;
        self.waker.wake()?;
        rx.recv()?
    }

    fn watched_paths(&self) -> Result<Vec<WatchedPath>> {
        self.watched_paths_inner()
    }

    fn kind() -> crate::WatcherKind {
        crate::WatcherKind::Inotify
    }
}

impl Drop for INotifyWatcher {
    fn drop(&mut self) {
        // The worker may have already stopped. Cleanup must not panic.
        if self.channel.send(EventLoopMsg::Shutdown).is_ok() {
            let _ = self.waker.wake();
        }
    }
}

