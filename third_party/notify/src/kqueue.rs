//! Watcher implementation for the kqueue API
//!
//! The kqueue() system call provides a generic method of notifying the user
//! when an event happens or a condition holds, based on the results of small
//! pieces of kernel code termed filters.

use super::event::*;
use super::{
    Config, Error, ErrorKind, EventHandler, EventKindMask, RecursiveMode, Result, WatchedPath,
    Watcher,
};
use crate::paths::{WatchPath, absolute_path, reported_path};
use crate::walk::{
    WalkFailure,
    recursive::{
        WalkRoots, WatchMetadata as Watch, preserved_watch_roots, recursive_user_watch_ancestor,
        subtree, update_watch_user_data, watch_removal_paths,
    },
};
use crate::{Receiver, Sender, unbounded};
use kqueue::{EventData, EventFilter, FilterFlag, Ident};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::metadata;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use walkdir::WalkDir;

const KQUEUE: mio::Token = mio::Token(0);
const MESSAGE: mio::Token = mio::Token(1);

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
    kqueue: kqueue::Watcher,
    registration_pending: bool,
    event_handler: Box<dyn EventHandler>,
    watches: HashMap<PathBuf, Watch>,
    /// The paths in `watches`, ordered so that removing a directory finds the watches below it
    /// without scanning every watch.
    watch_paths: BTreeSet<PathBuf>,
    follow_symlinks: bool,
    event_kinds: EventKindMask,
}

/// Watcher implementation based on kqueue
#[derive(Debug)]
pub struct KqueueWatcher {
    channel: Sender<EventLoopMsg>,
    waker: Arc<mio::Waker>,
}

enum EventLoopMsg {
    AddWatch(WatchPath, RecursiveMode, Sender<Result<()>>),
    RemoveWatch(PathBuf, Sender<Result<()>>),
    GetWatchedPaths(Sender<Vec<WatchedPath>>),
    Shutdown,
}

/// Errors from one watch request or event batch. Failed paths are retried in later batches.
#[derive(Default)]
struct WatchErrors {
    reported: HashSet<PathBuf>,
    errors: Vec<Error>,
}

impl WatchErrors {
    fn handle(&mut self, error: Error, absolute: Option<&Path>, is_user_watch: bool) -> Result<()> {
        if is_user_watch {
            return Err(error);
        }
        match WalkFailure::of(&error.kind) {
            WalkFailure::Skip => {}
            WalkFailure::Report => {
                if absolute.is_none_or(|path| self.reported.insert(path.to_path_buf())) {
                    self.errors.push(error);
                }
            }
            // A previous error for this path must not hide a watch limit failure.
            WalkFailure::Abort => return Err(error),
        }
        Ok(())
    }
}

impl EventLoop {
    pub fn new(
        kqueue: kqueue::Watcher,
        event_handler: Box<dyn EventHandler>,
        follow_symlinks: bool,
        event_kinds: EventKindMask,
    ) -> Result<Self> {
        let (event_loop_tx, event_loop_rx) = unbounded::<EventLoopMsg>();
        let poll = mio::Poll::new()?;

        let event_loop_waker = Arc::new(mio::Waker::new(poll.registry(), MESSAGE)?);

        let kqueue_fd = kqueue.as_raw_fd();
        let mut evented_kqueue = mio::unix::SourceFd(&kqueue_fd);
        poll.registry()
            .register(&mut evented_kqueue, KQUEUE, mio::Interest::READABLE)?;

        let event_loop = EventLoop {
            running: true,
            poll,
            event_loop_waker,
            event_loop_tx,
            event_loop_rx,
            kqueue,
            registration_pending: false,
            event_handler,
            watches: HashMap::new(),
            watch_paths: BTreeSet::new(),
            follow_symlinks,
            event_kinds,
        };
        Ok(event_loop)
    }

    // Run the event loop.
    pub fn run(self) -> Result<()> {
        thread::Builder::new()
            .name("notify-rs kqueue loop".to_string())
            .spawn(|| self.event_loop_thread())?;
        Ok(())
    }

    fn event_loop_thread(mut self) {
        let mut events = mio::Events::with_capacity(16);
        loop {
            // Wait for something to happen.
            match self.poll.poll(&mut events, None) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.event_handler.handle_event(Err(Error::io(e)));
                    break;
                }
                Ok(()) => {}
            }

            // Process whatever happened.
            for event in &events {
                self.handle_event(event);
                if !self.running {
                    return;
                }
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
            KQUEUE => {
                // inotify has something to tell us.
                self.handle_kqueue()
            }
            _ => unreachable!(),
        }
    }

    fn handle_messages(&mut self) {
        while let Ok(msg) = self.event_loop_rx.try_recv() {
            match msg {
                EventLoopMsg::AddWatch(path, recursive_mode, tx) => {
                    // The watch of a renamed or removed file ends when its event is handled.
                    // Handle the pending events first: a watch that is about to end would
                    // otherwise make the request skip the file that its path names now.
                    self.handle_kqueue();
                    if !self.running {
                        let _ = tx.send(Err(
                            Error::generic("kqueue worker stopped after polling failed")
                                .add_path(path.requested),
                        ));
                        break;
                    }
                    let _ = tx.send(self.add_watch(path, recursive_mode.is_recursive(), true));
                }
                EventLoopMsg::RemoveWatch(path, tx) => {
                    let _ = tx.send(self.unwatch(path));
                }
                EventLoopMsg::GetWatchedPaths(tx) => {
                    let _ = tx.send(
                        self.watches
                            .iter()
                            .filter(|(_path, watch)| watch.is_user_watch)
                            .map(|(_path, watch)| {
                                WatchedPath::new(
                                    watch.reported_path.clone(),
                                    if watch.user_is_recursive {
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
                    self.running = false;
                    break;
                }
            }
        }
    }

    fn handle_kqueue(&mut self) {
        let mut remove_watches = Vec::new();
        let mut refresh_dirs = Vec::new();
        let mut pending_events = Vec::new();
        let mut errors = WatchErrors::default();
        let mut abort_additions = false;

        while let Some(event) = self.kqueue.poll(None) {
            log::trace!("kqueue event: {event:?}");

            match event {
                kqueue::Event {
                    data: EventData::Vnode(data),
                    ident: Ident::Filename(_, path),
                } => {
                    let path = PathBuf::from(path);
                    let watch = self.watches.get(&path);
                    let event_path = watch
                        .map(|watch| watch.reported_path.clone())
                        .unwrap_or_else(|| path.clone());
                    let event = match data {
                        // kqueue does not report the deleted entry's type, and watches
                        // do not retain it, so removals use RemoveKind::Any.
                        kqueue::Vnode::Delete => {
                            remove_watches.push((path.clone(), true));
                            Ok(Event::new(EventKind::Remove(RemoveKind::Any)).add_path(event_path))
                        }

                        // A write to a recursively watched directory may mean that a new file
                        // was created in it. Non-recursive directory watches do not track
                        // children, so guessing from read_dir would be unreliable.
                        // Non-recursive watches report the directory's data change instead.
                        // Context: https://github.com/notify-rs/notify/issues/644
                        kqueue::Vnode::Write
                            if watch.is_some_and(|watch| watch.is_recursive) && path.is_dir() =>
                        {
                            if !abort_additions {
                                refresh_dirs.push(WatchPath::from_parts(
                                    path.clone(),
                                    event_path.clone(),
                                    watch.and_then(|watch| watch.user_data),
                                ));
                            }
                            let error_path = event_path.clone();
                            // find which file is new in the directory by comparing it with our
                            // list of known watches
                            std::fs::read_dir(&path)
                                .map(|dir| {
                                    dir.filter_map(std::result::Result::ok)
                                        .map(|f| f.path())
                                        .find(|f| !self.watches.contains_key(f))
                                })
                                .map(|file| {
                                    if let Some(file) = file {
                                        let reported_file =
                                            reported_path(&path, &event_path, &file);
                                        Event::new(EventKind::Create(if file.is_dir() {
                                            CreateKind::Folder
                                        } else if file.is_file() {
                                            CreateKind::File
                                        } else {
                                            CreateKind::Other
                                        }))
                                        .add_path(reported_file)
                                    } else {
                                        Event::new(EventKind::Modify(ModifyKind::Data(
                                            DataChange::Any,
                                        )))
                                        .add_path(event_path)
                                    }
                                })
                                .map_err(|err| map_kqueue_io_error(err).add_path(error_path))
                        }

                        // data was written to this file
                        kqueue::Vnode::Write => Ok(Event::new(EventKind::Modify(
                            ModifyKind::Data(DataChange::Any),
                        ))
                        .add_path(event_path)),

                        /*
                        Extend and Truncate are just different names for the same
                        operation, extend is only used on FreeBSD, truncate everywhere
                        else
                        */
                        kqueue::Vnode::Extend | kqueue::Vnode::Truncate => Ok(Event::new(
                            EventKind::Modify(ModifyKind::Data(DataChange::Size)),
                        )
                        .add_path(event_path)),

                        /*
                        this kevent has the same problem as the delete kevent. The
                        only way i can think of providing "better" event with more
                        information is to do the diff our self, while this maybe do
                        able of delete. In this case it would somewhat expensive to
                        keep track and compare ever peace of metadata for every file
                        */
                        kqueue::Vnode::Attrib => Ok(Event::new(EventKind::Modify(
                            ModifyKind::Metadata(MetadataKind::Any),
                        ))
                        .add_path(event_path)),

                        // The link count changed, for example because a subdirectory was created
                        // or removed. mkdir, rmdir and rename also post NOTE_WRITE on the
                        // directory. The NOTE_WRITE handler adds watches for the new entries.
                        kqueue::Vnode::Link => {
                            Ok(Event::new(EventKind::Modify(ModifyKind::Any)).add_path(event_path))
                        }

                        // Kqueue not provide us with the information necessary to provide
                        // the new file name to the event.
                        kqueue::Vnode::Rename => {
                            remove_watches.push((path.clone(), true));
                            Ok(
                                Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Any)))
                                    .add_path(event_path),
                            )
                        }

                        // Access to the file was revoked via revoke(2) or the underlying file system was unmounted.
                        kqueue::Vnode::Revoke => {
                            remove_watches.push((path.clone(), true));
                            Ok(Event::new(EventKind::Remove(RemoveKind::Any)).add_path(event_path))
                        }

                        // On different BSD variants, different extra events may be present
                        #[allow(unreachable_patterns)]
                        _ => Ok(Event::new(EventKind::Other)),
                    };
                    // Filter events based on EventKindMask
                    // Errors always pass through, OK events only if they match the mask
                    match event {
                        Ok(e) if !self.event_kinds.matches(&e.kind) => {
                            // Event filtered out
                        }
                        Ok(mut e) => {
                            if let Some(user_data) = watch.and_then(|watch| watch.user_data) {
                                e = e.set_user_data(user_data);
                            }
                            pending_events.push(Ok(e));
                        }
                        Err(err) => {
                            let err =
                                err.set_user_data_opt(watch.and_then(|watch| watch.user_data));
                            if let Err(err) = errors.handle(err, Some(&path), false) {
                                if !abort_additions {
                                    errors.errors.push(err);
                                }
                                abort_additions = true;
                            }
                        }
                    }
                }
                kqueue::Event {
                    data: EventData::Error(error),
                    ..
                } => {
                    let kind = error.kind();
                    if kind == io::ErrorKind::Interrupted {
                        continue;
                    }
                    errors.errors.push(Error::io(error));
                    // The dependency also reports malformed events and unknown descriptors
                    // through this variant. Those errors do not make the queue unusable.
                    if matches!(kind, io::ErrorKind::InvalidData | io::ErrorKind::NotFound) {
                        continue;
                    }
                    self.running = false;
                    abort_additions = true;
                    break;
                }
                event => log::debug!("ignoring unexpected kqueue event: {event:?}"),
            }
        }

        for (path, remove_recursive) in remove_watches {
            // A prior removal in this batch may already have removed this path.
            if self.watches.contains_key(&path)
                && let Err(err) = self.remove_watch(path, remove_recursive)
            {
                errors.errors.push(err);
            }
        }

        // Until the removals above run, an entry that was removed and created again under the
        // same name still has the watch of the removed entry. A scan before the removals would
        // skip the new entry.
        let mut add_watches = Vec::new();
        let mut scanned = HashSet::new();
        for dir in refresh_dirs {
            if abort_additions {
                break;
            }
            // If the directory's watch was removed above, for example because the directory was
            // moved away, the path now names a different directory or nothing.
            if !self.watches.contains_key(&dir.absolute) || !scanned.insert(dir.absolute.clone()) {
                continue;
            }
            match self.untracked_entries(&dir, &mut errors) {
                Ok(entries) => add_watches.extend(entries),
                Err(err) => {
                    errors.errors.push(err);
                    abort_additions = true;
                }
            }
        }

        let watch_count = self.watches.len();
        for path in add_watches {
            if abort_additions {
                break;
            }
            // Overlapping refreshes can discover an entry already added by another walk.
            if self.watches.contains_key(&path.absolute) {
                continue;
            }
            if let Err(err) = self.add_watch_entries(path, true, false, &mut errors) {
                errors.errors.push(err);
                abort_additions = true;
            }
        }

        // watch() registers all watches, so call it once for the batch, including any watches
        // added before a walk failed.
        if self.running
            && self.watches.len() > watch_count
            && let Err(err) = self.register_watches()
        {
            errors.errors.push(err);
        }

        // Apply recursive watch changes before reporting the events that caused them. Event
        // handlers may react to a newly created directory immediately; once its create event is
        // delivered, changes made by that handler must be covered by the new directory watch.
        for event in errors.errors.into_iter().map(Err).chain(pending_events) {
            self.event_handler.handle_event(event);
        }
    }

    fn untracked_entries(
        &self,
        dir: &WatchPath,
        errors: &mut WatchErrors,
    ) -> Result<Vec<WatchPath>> {
        let entries = match std::fs::read_dir(&dir.absolute) {
            Ok(entries) => entries,
            Err(err) => {
                errors.handle(
                    map_kqueue_io_error(err)
                        .add_path(dir.requested.clone())
                        .set_user_data_opt(dir.user_data),
                    Some(&dir.absolute),
                    false,
                )?;
                return Ok(Vec::new());
            }
        };
        let mut paths = Vec::new();
        for entry in entries {
            match entry {
                Ok(entry) => {
                    let path = entry.path();
                    if !self.watches.contains_key(&path) {
                        let user_data = recursive_user_watch_ancestor(&path, |ancestor| {
                            self.watches.get(ancestor)
                        })
                        .and_then(|root| root.user_data);
                        // Keep the parent's spelling even when a different ancestor owns
                        // the recursive watch.
                        let mut child = dir.child(path);
                        child.user_data = user_data;
                        paths.push(child);
                    }
                }
                Err(err) => {
                    // The parent is known, but not which entry failed. Do not deduplicate these.
                    errors.handle(
                        map_kqueue_io_error(err)
                            .add_path(dir.requested.clone())
                            .set_user_data_opt(dir.user_data),
                        None,
                        false,
                    )?;
                }
            }
        }
        Ok(paths)
    }

    fn add_watch(
        &mut self,
        path: WatchPath,
        is_recursive: bool,
        is_user_watch: bool,
    ) -> Result<()> {
        let mut errors = WatchErrors::default();
        let result = self.add_watch_entries(path, is_recursive, is_user_watch, &mut errors);
        // Register the watches that were added even if adding failed partway. A watch that is in
        // `self.watches` but not registered never reports the deletion of its path, so it would
        // never be removed.
        let registration = if self.registration_pending || !matches!(result, Ok(false)) {
            self.register_watches()
        } else {
            Ok(())
        };
        for error in errors.errors {
            self.event_handler.handle_event(Err(error));
        }
        registration.and(result.map(|_| ()))
    }

    fn register_watches(&mut self) -> Result<()> {
        let result = self.kqueue.watch().map_err(map_kqueue_io_error);
        // Failed kevent registration can leave descriptors in the dependency's map.
        // A subsequent identical watch must retry even without a new descriptor.
        self.registration_pending = result.is_err();
        result
    }

    /// Returns whether the caller needs to register the watches with kqueue.
    /// Errors may leave partial additions that also need registration.
    fn add_watch_entries(
        &mut self,
        path: WatchPath,
        is_recursive: bool,
        is_user_watch: bool,
        errors: &mut WatchErrors,
    ) -> Result<bool> {
        let user_data =
            Watch::user_data_for(&path, is_user_watch, self.watches.get(&path.absolute));
        let path_is_dir = match metadata(&path.absolute) {
            Ok(metadata) => metadata.is_dir(),
            Err(err) => {
                return errors
                    .handle(
                        map_kqueue_io_error(err)
                            .add_path(path.requested)
                            .set_user_data_opt(user_data),
                        Some(&path.absolute),
                        is_user_watch,
                    )
                    .map(|()| false);
            }
        };
        let requested_is_recursive = is_recursive && path_is_dir;
        // Registration passes every watch to the kernel again, so only a new descriptor asks for
        // it. A path that is already watched keeps its descriptor and adds no entry.
        let mut watch_count = self.watches.len();
        if is_user_watch
            && let Some(watch) = self
                .watches
                .get(&path.absolute)
                .filter(|watch| watch.is_user_watch)
        {
            if watch.user_is_recursive == requested_is_recursive
                && watch.reported_path == path.requested
            {
                // The same request again keeps the watches, and the walk below adds the
                // entries that an earlier walk could not watch.
                if watch.user_data != path.user_data {
                    let preserved_roots =
                        preserved_watch_roots(&path.absolute, false, self.watches.iter());
                    update_watch_user_data(
                        &path.absolute,
                        requested_is_recursive,
                        path.user_data,
                        &preserved_roots,
                        self.watches.iter_mut(),
                    );
                }
            } else {
                // Rewatching an explicit user watch replaces its requested mode and reported
                // path instead of merging with the previous metadata. If the current entry
                // also carries recursive coverage from an ancestor, remember that ancestor
                // before removal so we can rebuild that inherited coverage below.
                let inherited_recursive_root =
                    if !requested_is_recursive && path_is_dir && watch.is_recursive {
                        recursive_user_watch_ancestor(&path.absolute, |ancestor| {
                            self.watches.get(ancestor)
                        })
                    } else {
                        None
                    };
                let replaced_path = path.absolute.clone();
                self.remove_watch(replaced_path.clone(), false)?;
                // The watches that are added again below have new descriptors.
                watch_count = self.watches.len();

                if let Some(ancestor) = inherited_recursive_root {
                    // Removing a directory watch removes its recursively inherited children
                    // too. Re-add them as non-user watches so the ancestor recursive watch
                    // still covers this subtree after the user watch is replaced.
                    self.add_recursive_watch(ancestor.child(replaced_path), false, errors)?;
                }
            }
        }

        // If the watch is not recursive, or if we determine (by stat'ing the path to get its
        // metadata) that the watched path is not a directory, add a single path watch.
        if !requested_is_recursive {
            let absolute = path.absolute.clone();
            if let Err(err) = self.add_single_watch(path, false, is_user_watch) {
                errors.handle(err, Some(&absolute), is_user_watch)?;
            }
        } else {
            self.add_recursive_watch(path, is_user_watch, errors)?;
        }

        Ok(self.watches.len() > watch_count)
    }

    fn add_recursive_watch(
        &mut self,
        root: WatchPath,
        is_user_watch: bool,
        errors: &mut WatchErrors,
    ) -> Result<()> {
        // Only the path that a user asked for is always entered. A walk that continues a recursive
        // watch above `root` watches a link there, and enters it only when it follows links.
        let mut walk = WalkDir::new(&root.absolute)
            .follow_links(self.follow_symlinks)
            .follow_root_links(is_user_watch)
            .into_iter();
        let mut roots = WalkRoots::new(root);
        while let Some(entry) = walk.next() {
            if self.add_walk_entry(entry, &mut roots, is_user_watch, errors)? {
                walk.skip_current_dir();
            }
        }
        Ok(())
    }

    /// Add one walk entry, returning whether to skip its directory after a failed registration.
    fn add_walk_entry(
        &mut self,
        entry: walkdir::Result<walkdir::DirEntry>,
        roots: &mut WalkRoots,
        is_user_watch: bool,
        errors: &mut WatchErrors,
    ) -> Result<bool> {
        let (depth, absolute, result, is_dir) = match entry {
            Ok(entry) => {
                let depth = entry.depth();
                let is_dir = entry.file_type().is_dir();
                let absolute = entry.into_path();
                let path = roots.entry(absolute.clone(), self.watches.get(&absolute));
                // The watch records whether the walk enters the path: a directory, a link that
                // the walk follows, or the path that a user asked for. Later decisions rely on
                // the record, because the path can become unreadable.
                let is_entered = is_dir || (is_user_watch && depth == 0);
                let result = self.add_single_watch(path, is_entered, is_user_watch && depth == 0);
                (depth, Some(absolute), result, is_dir)
            }
            Err(err) => {
                let depth = err.depth();
                let absolute = err.path().map(Path::to_path_buf);
                let path = absolute
                    .as_ref()
                    .map(|path| roots.entry(path.clone(), self.watches.get(path)));
                let user_data = path.as_ref().and_then(|path| {
                    Watch::user_data_for(
                        path,
                        is_user_watch && depth == 0,
                        self.watches.get(&path.absolute),
                    )
                });
                let error = map_walkdir_error(err)
                    .set_paths(path.into_iter().map(|path| path.requested).collect())
                    .set_user_data_opt(user_data);
                (depth, absolute, Err(error), false)
            }
        };
        let skip_directory = is_dir && result.is_err();
        if let Err(err) = result {
            // WalkDir can yield the root and then a depth-zero error from reading it.
            errors.handle(err, absolute.as_deref(), is_user_watch && depth == 0)?;
        }
        Ok(skip_directory)
    }

    /// Adds a single watch to the kqueue.
    ///
    /// The caller of this function must call `self.kqueue.watch()` afterwards to register the new watch.
    fn add_single_watch(
        &mut self,
        path: WatchPath,
        is_recursive: bool,
        is_user_watch: bool,
    ) -> Result<()> {
        let existing_watch = self.watches.get(&path.absolute);
        let user_data = Watch::user_data_for(&path, is_user_watch, existing_watch);
        // add_filename opens the path for reading, which can block on a FIFO. Check the
        // target type, including through symlinks, before either watch-addition path opens it.
        let file_type = metadata(&path.absolute)
            .map_err(|err| {
                map_kqueue_io_error(err)
                    .add_path(path.requested.clone())
                    .set_user_data_opt(user_data)
            })?
            .file_type();
        if !file_type.is_file() && !file_type.is_dir() {
            if is_user_watch {
                return Err(Error::io(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "kqueue only supports watching regular files and directories",
                ))
                .add_path(path.requested)
                .set_user_data_opt(user_data));
            }
            log::debug!(
                "skipping kqueue watch for special file: {}",
                path.absolute.display()
            );
            return Ok(());
        }

        let event_filter = EventFilter::EVFILT_VNODE;
        let filter_flags = FilterFlag::NOTE_DELETE
            | FilterFlag::NOTE_WRITE
            | FilterFlag::NOTE_EXTEND
            | FilterFlag::NOTE_ATTRIB
            | FilterFlag::NOTE_LINK
            | FilterFlag::NOTE_RENAME
            | FilterFlag::NOTE_REVOKE;

        // A watched path keeps its descriptor. `add_filename` would open the path again and close
        // the old descriptor, which drops its pending events, and the new descriptor reports
        // nothing until the caller registers it.
        if existing_watch.is_none() {
            log::trace!("adding kqueue watch: {}", path.absolute.display());

            self.kqueue
                .add_filename(&path.absolute, event_filter, filter_flags)
                .map_err(|e| {
                    map_kqueue_io_error(e)
                        .add_path(path.requested.clone())
                        .set_user_data_opt(user_data)
                })?;
        }
        let watch = Watch::new(&path, is_recursive, is_user_watch, existing_watch);
        self.watch_paths.insert(path.absolute.clone());
        self.watches.insert(path.absolute, watch);

        Ok(())
    }

    /// Removes the user watch of `path`.
    ///
    /// A recursive watch above `path` covers it again, as it did before the user watched `path`.
    fn unwatch(&mut self, path: PathBuf) -> Result<()> {
        if !self
            .watches
            .get(&path)
            .is_some_and(|watch| watch.is_user_watch)
        {
            // A watch that a recursive walk added is part of the recursive watch above it.
            return Err(Error::watch_not_found().add_path(path));
        }
        // A recursive watch covers `path` when its walk entered the parent, as it does for a new
        // entry.
        let root = path
            .parent()
            .and_then(|parent| self.watches.get(parent))
            .filter(|parent| parent.is_recursive)
            .and_then(|_| {
                recursive_user_watch_ancestor(&path, |ancestor| self.watches.get(ancestor))
            });
        let Some(root) = root else {
            return self.remove_watch(path, false);
        };
        // A path that cannot be examined keeps its watches: the recursive watch may need them.
        let is_link =
            |path: &PathBuf| std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_symlink());
        let (owned, _) = watch_removal_paths(false, self.descendants(&path));
        if !self.follow_symlinks {
            // The walk of the recursive watch watches a link but does not enter it.
            if is_link(&path) {
                self.remove_descendants(&path, false)?;
                if let Some(watch) = self.watches.get_mut(&path) {
                    watch.is_recursive = false;
                }
            }
        } else {
            // The walk of `path` followed the links to the directories above it. To the walk of
            // the recursive watch, which passes through those directories, such a link is a loop.
            let above: Vec<_> = path
                .ancestors()
                .skip(1)
                .take_while(|dir| dir.starts_with(&root.absolute))
                .filter_map(|dir| metadata(dir).ok())
                .map(|meta| (meta.dev(), meta.ino()))
                .collect();
            let loops: Vec<_> = owned
                .iter()
                .chain([&path])
                .filter(|link| {
                    is_link(link)
                        && metadata(link)
                            .is_ok_and(|meta| above.contains(&(meta.dev(), meta.ino())))
                })
                .cloned()
                .collect();
            for link in loops {
                if self.watches.contains_key(&link) {
                    self.remove_watch(link, false)?;
                }
            }
        }
        // The remaining descriptors stay, because adding them again can fail, and only what they
        // report changes.
        for owned in owned.into_iter().chain([path]) {
            if let Some(watch) = self.watches.get_mut(&owned) {
                watch.inherit(&root, owned);
            }
        }
        Ok(())
    }

    fn remove_watch(&mut self, path: PathBuf, remove_recursive: bool) -> Result<()> {
        log::trace!("removing kqueue watch: {}", path.display());

        let watch = self
            .watches
            .remove(&path)
            .ok_or_else(Error::watch_not_found)?;
        self.watch_paths.remove(&path);
        let removal = self
            .kqueue
            .remove_filename(&path, EventFilter::EVFILT_VNODE)
            .map_err(|e| Error::io(e).add_path(path.clone()));
        let descendants = if watch.is_recursive || remove_recursive {
            self.remove_descendants(&path, remove_recursive)
        } else {
            Ok(())
        };
        removal.and(descendants)
    }

    fn descendants<'a>(&'a self, path: &'a Path) -> impl Iterator<Item = (&'a PathBuf, &'a Watch)> {
        subtree(&self.watch_paths, path)
            .filter(move |below| *below != path)
            .map(|below| (below, &self.watches[below]))
    }

    /// Removes the watches below `path`. Unless `remove_recursive`, the user watches below it
    /// and what they cover stay.
    fn remove_descendants(&mut self, path: &Path, remove_recursive: bool) -> Result<()> {
        let (remove_list, reset_list) =
            watch_removal_paths(remove_recursive, self.descendants(path));
        let mut first_error = None;
        for p in remove_list {
            // The dependency removes its entry and closes its descriptor even if
            // kevent deletion fails; keeping our local entry cannot recover it.
            let removal = self.kqueue.remove_filename(&p, EventFilter::EVFILT_VNODE);
            self.watches.remove(&p);
            self.watch_paths.remove(&p);
            if let Err(error) = removal {
                first_error.get_or_insert_with(|| Error::io(error).add_path(p));
            }
        }
        for p in reset_list {
            if let Some(watch) = self.watches.get_mut(&p) {
                watch.is_recursive = watch.user_is_recursive;
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

fn map_walkdir_error(e: walkdir::Error) -> Error {
    if e.io_error().is_some() {
        // Safe to unwrap because the error has an I/O source.
        map_kqueue_io_error(e.into_io_error().unwrap())
    } else {
        Error::generic(&e.to_string())
    }
}

fn map_kqueue_io_error(error: io::Error) -> Error {
    match error.raw_os_error() {
        Some(libc::EMFILE) | Some(libc::ENFILE) => Error::new(ErrorKind::MaxFilesWatch),
        _ => Error::io_watch(error),
    }
}

impl KqueueWatcher {
    fn from_event_handler(
        event_handler: Box<dyn EventHandler>,
        follow_symlinks: bool,
        event_kinds: EventKindMask,
    ) -> Result<Self> {
        let kqueue = kqueue::Watcher::new()?;
        let event_loop = EventLoop::new(kqueue, event_handler, follow_symlinks, event_kinds)?;
        let channel = event_loop.event_loop_tx.clone();
        let waker = event_loop.event_loop_waker.clone();
        event_loop.run()?;
        Ok(KqueueWatcher { channel, waker })
    }

    fn watch_inner(&mut self, path: &Path, config: crate::WatchPathConfig) -> Result<()> {
        let pb = WatchPath::new(path, config.user_data())?;
        let (tx, rx) = unbounded();
        let msg = EventLoopMsg::AddWatch(pb, config.recursive_mode(), tx);

        self.channel
            .send(msg)
            .map_err(|e| Error::generic(&e.to_string()))?;
        self.waker
            .wake()
            .map_err(|e| Error::generic(&e.to_string()))?;
        rx.recv().map_err(|e| Error::generic(&e.to_string()))?
    }

    fn unwatch_inner(&mut self, path: &Path) -> Result<()> {
        let pb = absolute_path(path)?;
        let (tx, rx) = unbounded();
        let msg = EventLoopMsg::RemoveWatch(pb, tx);

        self.channel
            .send(msg)
            .map_err(|e| Error::generic(&e.to_string()))?;
        self.waker
            .wake()
            .map_err(|e| Error::generic(&e.to_string()))?;
        rx.recv().map_err(|e| Error::generic(&e.to_string()))?
    }

    fn watched_paths_inner(&self) -> Result<Vec<WatchedPath>> {
        let (tx, rx) = unbounded();
        self.channel.send(EventLoopMsg::GetWatchedPaths(tx))?;
        self.waker.wake()?;
        rx.recv().map_err(Error::from)
    }
}

impl Watcher for KqueueWatcher {
    /// Create a new watcher.
    fn new<F: EventHandler>(event_handler: F, config: Config) -> Result<Self> {
        Self::from_event_handler(
            Box::new(event_handler),
            config.follow_symlinks(),
            config.event_kinds(),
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

    fn watched_paths(&self) -> Result<Vec<WatchedPath>> {
        self.watched_paths_inner()
    }

    fn kind() -> crate::WatcherKind {
        crate::WatcherKind::Kqueue
    }
}

impl Drop for KqueueWatcher {
    fn drop(&mut self) {
        // The worker may have already stopped. Cleanup must not panic.
        if self.channel.send(EventLoopMsg::Shutdown).is_ok() {
            let _ = self.waker.wake();
        }
    }
}


