//! Generic Watcher implementation based on polling
//!
//! Checks the `watch`ed paths periodically to detect changes. This implementation only uses
//! Rust stdlib APIs and should work on all of the platforms it supports.

use crate::{
    Config, Error, EventHandler, Receiver, RecursiveMode, Sender, Watcher,
    paths::{WatchPath, absolute_path},
    unbounded,
};
use std::{
    cell::RefCell,
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    thread,
    time::Duration,
};

pub(crate) enum PollMessage {
    Poll,
    PollAndWait(Sender<crate::Result<()>>),
}

// Only nonblocking requests coalesce. A blocking request always has its own scan and reply.
const IDLE: u8 = 0;
const QUEUED: u8 = 1;
const CLOSED: u8 = 2;

struct ClosePollQueue(Arc<AtomicU8>);

impl Drop for ClosePollQueue {
    fn drop(&mut self) {
        self.0.store(CLOSED, Ordering::Release);
    }
}

thread_local! {
    static ACTIVE_SCANS: RefCell<Vec<*const Mutex<DataBuilder>>> = const { RefCell::new(Vec::new()) };
}

// Both kinds of callback run inline with the scan. Track active watchers on this thread so
// synchronous calls back into them fail before acquiring their locks or waiting for them.
struct ScanGuard;

impl ScanGuard {
    fn enter(builder: &Arc<Mutex<DataBuilder>>) -> Self {
        ACTIVE_SCANS.with(|scans| scans.borrow_mut().push(Arc::as_ptr(builder)));
        Self
    }
}

impl Drop for ScanGuard {
    fn drop(&mut self) {
        ACTIVE_SCANS.with(|scans| scans.borrow_mut().pop());
    }
}

/// Event sent for registered handlers on initial directory scans
pub type ScanEvent = crate::Result<PathBuf>;

/// Handler trait for receivers of [`ScanEvent`].
/// Very much the same as [`EventHandler`], but including the Result.
///
/// See the full example for more information.
pub trait ScanEventHandler: Send + 'static {
    /// Handles an event.
    fn handle_event(&mut self, event: ScanEvent);
}

impl<F> ScanEventHandler for F
where
    F: FnMut(ScanEvent) + Send + 'static,
{
    fn handle_event(&mut self, event: ScanEvent) {
        (self)(event);
    }
}

#[cfg(feature = "crossbeam-channel")]
impl ScanEventHandler for crossbeam_channel::Sender<ScanEvent> {
    fn handle_event(&mut self, event: ScanEvent) {
        let _ = self.send(event);
    }
}

#[cfg(feature = "flume")]
impl ScanEventHandler for flume::Sender<ScanEvent> {
    fn handle_event(&mut self, event: ScanEvent) {
        let _ = self.send(event);
    }
}

impl ScanEventHandler for std::sync::mpsc::Sender<ScanEvent> {
    fn handle_event(&mut self, event: ScanEvent) {
        let _ = self.send(event);
    }
}

impl ScanEventHandler for () {
    fn handle_event(&mut self, _event: ScanEvent) {}
}

use data::{DataBuilder, WatchData};
mod data {
    use crate::{
        EventHandler, RecursiveMode,
        event::{CreateKind, DataChange, Event, EventKind, MetadataKind, ModifyKind, RemoveKind},
        paths::{WatchPath, reported_path},
    };
    use notify_types::event::EventKindMask;
    use std::{
        cell::RefCell,
        collections::{HashMap, HashSet},
        fmt::{self, Debug},
        fs::{self, File, Metadata},
        io::{self, Read},
        path::{Path, PathBuf},
    };
    use walkdir::WalkDir;
    use xxhash_rust::xxh3::Xxh3Default;

    use super::ScanEventHandler;

    const NANOS_PER_SECOND: i128 = 1_000_000_000;

    fn system_time_to_nanos(time: std::time::SystemTime) -> i128 {
        match time.duration_since(std::time::SystemTime::UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i128,
            Err(e) => -(e.duration().as_nanos() as i128),
        }
    }

    /// Builder for [`WatchData`] & [`PathData`].
    pub(super) struct DataBuilder {
        emitter: EventEmitter,
        scan_emitter: Option<Box<RefCell<dyn ScanEventHandler>>>,
        compare_contents: bool,
    }

    impl DataBuilder {
        pub(super) fn new<F, G>(
            event_handler: F,
            compare_content: bool,
            scan_emitter: Option<G>,
            event_kinds: EventKindMask,
        ) -> Self
        where
            F: EventHandler,
            G: ScanEventHandler,
        {
            let scan_emitter = match scan_emitter {
                None => None,
                Some(v) => {
                    // workaround for a weird type resolution bug when directly going to dyn Trait
                    let intermediate: Box<RefCell<dyn ScanEventHandler>> =
                        Box::new(RefCell::new(v));
                    Some(intermediate)
                }
            };
            Self {
                emitter: EventEmitter::new(event_handler, event_kinds),
                scan_emitter,
                compare_contents: compare_content,
            }
        }

        /// Create [`WatchData`].
        ///
        /// This function will return `Err(_)` if can not retrieve metadata from
        /// the path location. (e.g., not found).
        pub(super) fn build_watch_data(
            &self,
            root: WatchPath,
            is_recursive: bool,
            follow_symlinks: bool,
        ) -> crate::Result<WatchData> {
            WatchData::new(self, root, is_recursive, follow_symlinks)
        }
    }

    impl Debug for DataBuilder {
        fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.debug_struct("DataBuilder")
                .field("compare_contents", &self.compare_contents)
                .finish()
        }
    }

    #[derive(Debug)]
    pub(super) struct WatchData {
        scope: ScanScope,
        all_path_data: HashMap<PathBuf, PathData>,
    }

    #[derive(Debug)]
    struct ScanScope {
        root: PathBuf,
        requested_root: PathBuf,
        user_data: Option<u64>,
        is_recursive: bool,
        follow_symlinks: bool,
    }

    impl WatchData {
        /// Scan filesystem and create a new `WatchData`.
        ///
        /// # Side effect
        ///
        /// This function may send event by `data_builder.emitter`.
        fn new(
            data_builder: &DataBuilder,
            root: WatchPath,
            is_recursive: bool,
            follow_symlinks: bool,
        ) -> crate::Result<Self> {
            // Creating a watch on a path that cannot be stat-ed (e.g. because it
            // does not exist) fails the `poll_watcher.watch(root, ..)` call, so
            // the error is reported to the caller instead of silently skipping
            // the path. `Error::io_watch` maps `io::ErrorKind::NotFound` to
            // `ErrorKind::PathNotFound`, matching the other backends.
            //
            // This is intentionally different from *POLLING* a watch: when a
            // watched path disappears, the existing watch is kept and io errors
            // encountered while scanning are emitted as events instead.
            fs::metadata(&root.absolute)
                .map_err(|e| crate::Error::io_watch(e).add_path(root.requested.clone()))?;

            let mut watch = Self {
                scope: ScanScope {
                    root: root.absolute,
                    requested_root: root.requested,
                    user_data: root.user_data,
                    is_recursive,
                    follow_symlinks,
                },
                all_path_data: HashMap::new(),
            };
            watch.all_path_data = watch
                .scope
                .scan(data_builder, true, &mut HashSet::new())
                .entries()
                .collect();
            Ok(watch)
        }

        /// Rescan filesystem and update this `WatchData`.
        ///
        /// # Side effect
        ///
        /// This function may emit event by `data_builder.emitter`.
        pub(super) fn rescan(&mut self, data_builder: &DataBuilder) {
            let mut uncertain_paths = HashSet::new();
            let scan = self.scope.scan(data_builder, false, &mut uncertain_paths);
            let (root, requested, user_data) = (
                &self.scope.root,
                &self.scope.requested_root,
                self.scope.user_data,
            );
            let emit = |kind, path: &Path| {
                data_builder
                    .emitter
                    .emit_kind(kind, path, root, requested, user_data)
            };
            for (path, mut new) in scan.entries() {
                new.seen = true;
                if let Some(old) = self.all_path_data.get_mut(&path) {
                    if old.kind != new.kind {
                        emit(old.kind.remove(), &path);
                        emit(new.kind.create(), &path);
                    } else {
                        if let Some(kind) = old.modified_kind(&new) {
                            emit(kind, &path);
                        }
                        // Keep the last successful hash, not an assertion about this scan.
                        new.hash = new.hash.or(old.hash);
                    }
                    *old = new;
                } else {
                    emit(new.kind.create(), &path);
                    self.all_path_data.insert(path, new);
                }
            }

            // Nothing unobserved below an incomplete listing can be inferred to be absent.
            let complete_scan = uncertain_paths.is_empty();
            for (path, old) in self.all_path_data.extract_if(|path, data| {
                !std::mem::take(&mut data.seen)
                    && (complete_scan
                        || !path.ancestors().any(|part| uncertain_paths.contains(part)))
            }) {
                emit(old.kind.remove(), &path);
            }
        }

        pub(super) fn recursive_mode(&self) -> RecursiveMode {
            if self.scope.is_recursive {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            }
        }

        pub(super) fn requested_root(&self) -> &Path {
            &self.scope.requested_root
        }
    }

    impl ScanScope {
        fn scan<'a>(
            &'a self,
            builder: &'a DataBuilder,
            is_initial: bool,
            uncertain_paths: &'a mut HashSet<PathBuf>,
        ) -> Scan<'a> {
            Scan {
                root: &self.root,
                requested_root: &self.requested_root,
                user_data: self.user_data,
                depth: Self::dir_scan_depth(self.is_recursive),
                follow_symlinks: self.follow_symlinks,
                is_initial,
                builder,
                uncertain_paths,
            }
        }

        fn dir_scan_depth(is_recursive: bool) -> usize {
            if is_recursive { usize::MAX } else { 1 }
        }
    }

    struct Scan<'a> {
        root: &'a Path,
        requested_root: &'a Path,
        user_data: Option<u64>,
        depth: usize,
        follow_symlinks: bool,
        is_initial: bool,
        builder: &'a DataBuilder,
        uncertain_paths: &'a mut HashSet<PathBuf>,
    }

    impl<'a> Scan<'a> {
        fn entries(mut self) -> impl Iterator<Item = (PathBuf, PathData)> + 'a {
            log::trace!("rescanning {:?}", self.root);
            WalkDir::new(self.root)
                .follow_links(self.follow_symlinks)
                .max_depth(self.depth)
                .into_iter()
                .filter_map(move |result| {
                    let entry = match result {
                        Ok(entry) => entry,
                        Err(err) => {
                            self.walk_error(err);
                            return None;
                        }
                    };
                    let metadata = match entry.metadata() {
                        Ok(metadata) => metadata,
                        Err(err) => {
                            self.walk_error(err);
                            return None;
                        }
                    };
                    let path = entry.into_path();
                    let report_path = || reported_path(self.root, self.requested_root, &path);

                    if let Some(emitter) = self
                        .builder
                        .scan_emitter
                        .as_ref()
                        .filter(|_| self.is_initial)
                    {
                        emitter.borrow_mut().handle_event(Ok(report_path()));
                    }
                    let mut data = PathData::new(&metadata);
                    if data.kind == PathKind::File && self.builder.compare_contents {
                        match content_hash(&path) {
                            Ok(hash) => data.hash = Some(hash),
                            Err(err) => self.builder.emitter.emit_error(
                                crate::Error::io(err),
                                report_path(),
                                self.user_data,
                            ),
                        }
                    }

                    Some((path, data))
                })
        }

        fn walk_error(&mut self, err: walkdir::Error) {
            log::warn!("walkdir error scanning {err:?}");
            let known_path = err.path();
            let definite_absence = known_path.is_some()
                && err
                    .io_error()
                    .is_some_and(|err| err.kind() == io::ErrorKind::NotFound);
            // Walkdir can return pathless iteration and handle errors. Be conservative about
            // absence for the whole watch when the incomplete subtree cannot be identified.
            let path = known_path.unwrap_or(self.root);
            if !definite_absence {
                self.uncertain_paths.insert(path.to_path_buf());
            }
            let reported = reported_path(self.root, self.requested_root, path);
            let error = if err.io_error().is_some() {
                crate::Error::io(err.into_io_error().expect("checked walk error kind"))
            } else {
                crate::Error::generic(&err.to_string())
            };
            self.builder
                .emitter
                .emit_error(error, reported, self.user_data);
        }
    }

    #[derive(Debug, Copy, Clone, PartialEq, Eq)]
    enum PathKind {
        Directory,
        File,
        Symlink,
        Other,
    }

    impl PathKind {
        fn create(self) -> EventKind {
            EventKind::Create(match self {
                Self::Directory => CreateKind::Folder,
                Self::File => CreateKind::File,
                Self::Symlink | Self::Other => CreateKind::Other,
            })
        }

        fn remove(self) -> EventKind {
            EventKind::Remove(match self {
                Self::Directory => RemoveKind::Folder,
                Self::File => RemoveKind::File,
                Self::Symlink | Self::Other => RemoveKind::Other,
            })
        }
    }

    #[derive(Debug)]
    struct PathData {
        kind: PathKind,
        mtime: i128,
        size: Option<u64>,
        /// The last successful content hash for the current file kind, if enabled.
        hash: Option<u64>,
        seen: bool,
    }

    impl PathData {
        fn new(metadata: &Metadata) -> Self {
            let file_type = metadata.file_type();
            let kind = if file_type.is_dir() {
                PathKind::Directory
            } else if file_type.is_file() {
                PathKind::File
            } else if file_type.is_symlink() {
                PathKind::Symlink
            } else {
                PathKind::Other
            };
            let mut mtime = metadata.modified().map_or(0, system_time_to_nanos);
            if kind == PathKind::Directory {
                // Keep second precision to avoid redundant directory events for child changes.
                mtime = mtime / NANOS_PER_SECOND * NANOS_PER_SECOND;
            }
            Self {
                kind,
                mtime,
                size: (kind == PathKind::File).then_some(metadata.len()),
                hash: None,
                seen: false,
            }
        }

        fn modified_kind(&self, new: &Self) -> Option<EventKind> {
            let same_contents = self.hash.zip(new.hash).map(|(old, new)| old == new);
            if same_contents == Some(false) || new.size != self.size {
                Some(EventKind::Modify(ModifyKind::Data(DataChange::Any)))
            } else if new.mtime == self.mtime {
                None
            } else if new.size.is_some() && same_contents.is_none() {
                // A regular file's write time cannot tell a write from a touch.
                Some(EventKind::Modify(ModifyKind::Data(DataChange::Any)))
            } else {
                Some(EventKind::Modify(ModifyKind::Metadata(
                    MetadataKind::WriteTime,
                )))
            }
        }
    }

    /// Get hash value for the data content in given file `path`.
    fn content_hash(path: &Path) -> io::Result<u64> {
        let mut file = File::open(path)?;
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, GetFileType};

            // Classify the object actually opened, not the earlier WalkDir observation.
            // SAFETY: the handle is borrowed from a live, owned File.
            if unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "not a disk file",
                ));
            }
        }
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a regular file",
            ));
        }

        let mut hasher = Xxh3Default::new();
        let mut buf = [0u8; 8 * 1024];

        loop {
            let n = match file.read(&mut buf) {
                Ok(0) => break,
                Ok(len) => len,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };

            hasher.update(&buf[..n]);
        }

        Ok(hasher.digest())
    }

    /// Thin wrapper for outer event handler, for easy to use.
    struct EventEmitter {
        // Use `RefCell` to make sure `emit()` only need shared borrow of self (&self).
        // Use `Box` to make sure EventEmitter is Sized.
        handler: Box<RefCell<dyn EventHandler>>,
        /// Event kind filter - only events matching this mask are emitted.
        event_kinds: EventKindMask,
    }

    impl EventEmitter {
        fn new<F: EventHandler>(event_handler: F, event_kinds: EventKindMask) -> Self {
            Self {
                handler: Box::new(RefCell::new(event_handler)),
                event_kinds,
            }
        }

        /// Emit single event (errors always pass through).
        fn emit(&self, event: crate::Result<Event>) {
            self.handler.borrow_mut().handle_event(event);
        }

        fn emit_kind(
            &self,
            kind: EventKind,
            path: &Path,
            root: &Path,
            requested_root: &Path,
            user_data: Option<u64>,
        ) {
            if self.event_kinds.matches(&kind) {
                let mut event =
                    Event::new(kind).add_path(reported_path(root, requested_root, path));
                if let Some(user_data) = user_data {
                    event = event.set_user_data(user_data);
                }
                self.emit(Ok(event));
            }
        }

        fn emit_error(&self, err: crate::Error, path: PathBuf, user_data: Option<u64>) {
            self.emit(Err(err.add_path(path).set_user_data_opt(user_data)));
        }
    }
}

/// A [`Watcher`] that detects changes by periodically scanning paths.
///
/// Compares modification times and file sizes by default. Enable
/// [`Config::with_compare_contents`] to also compare file contents.
///
/// Create and remove events distinguish regular files (`File`), directories (`Folder`), and
/// other entries (`Other`). With [`Config::with_follow_symlinks`] enabled, symlinks are classified
/// by their targets; otherwise they are `Other`. Removal events use the last observed type.
/// A type replacement emits a removal followed by a creation at the same path.
///
/// Both callbacks run synchronously within a scan. Calls on the same watcher from either
/// callback to `poll_blocking`, `watch`, `unwatch`, or `watched_paths` return an error instead
/// of waiting on that scan. The nonblocking `poll` method can still request another scan.
#[derive(Debug)]
pub struct PollWatcher {
    watches: Arc<Mutex<HashMap<PathBuf, WatchData>>>,
    data_builder: Arc<Mutex<DataBuilder>>,
    want_to_stop: Arc<AtomicBool>,
    /// channel to the poll loop
    /// currently used only for manual polling
    message_channel: Sender<PollMessage>,
    poll_queue: Arc<AtomicU8>,
    delay: Option<Duration>,
    follow_sylinks: bool,
}

impl PollWatcher {
    /// Create a new [`PollWatcher`], configured as needed.
    pub fn new<F: EventHandler>(event_handler: F, config: Config) -> crate::Result<PollWatcher> {
        Self::with_opt::<_, ()>(event_handler, config, None)
    }

    /// Request a poll for changes without waiting for it to finish.
    ///
    /// Requests outstanding when the next manual scan starts may be coalesced into that scan.
    /// Use [`Config::with_manual_polling`] to disable automatic scans.
    pub fn poll(&self) -> crate::Result<()> {
        match self
            .poll_queue
            .compare_exchange(IDLE, QUEUED, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => self
                .message_channel
                .send(PollMessage::Poll)
                .map_err(|_| Error::generic("failed to send poll message")),
            Err(QUEUED) => Ok(()),
            Err(_) => Err(Error::generic("poll thread disconnected")),
        }
    }

    /// Actively poll for changes and block until that scan and its callbacks have completed.
    ///
    /// This is primarily useful together with [`Config::with_manual_polling`].
    pub fn poll_blocking(&self) -> crate::Result<()> {
        self.reject_during_scan()?;
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        self.message_channel
            .send(PollMessage::PollAndWait(done_tx))
            .map_err(|_| Error::generic("failed to send poll message"))?;
        done_rx
            .recv()
            .map_err(|_| Error::generic("poll thread disconnected"))?
    }

    /// Create a new [`PollWatcher`] with an scan event handler.
    ///
    /// `scan_fallback` is called on the initial scan with all files seen by the pollwatcher.
    pub fn with_initial_scan<F: EventHandler, G: ScanEventHandler>(
        event_handler: F,
        config: Config,
        scan_callback: G,
    ) -> crate::Result<PollWatcher> {
        Self::with_opt(event_handler, config, Some(scan_callback))
    }

    /// create a new [`PollWatcher`] with all options.
    fn with_opt<F: EventHandler, G: ScanEventHandler>(
        event_handler: F,
        config: Config,
        scan_callback: Option<G>,
    ) -> crate::Result<PollWatcher> {
        let data_builder = DataBuilder::new(
            event_handler,
            config.compare_contents(),
            scan_callback,
            config.event_kinds(),
        );

        let (tx, rx) = unbounded::<PollMessage>();

        let poll_watcher = PollWatcher {
            watches: Default::default(),
            data_builder: Arc::new(Mutex::new(data_builder)),
            want_to_stop: Arc::new(AtomicBool::new(false)),
            delay: config.poll_interval(),
            follow_sylinks: config.follow_symlinks(),
            message_channel: tx,
            poll_queue: Arc::new(AtomicU8::new(IDLE)),
        };

        poll_watcher.run(rx)?;

        Ok(poll_watcher)
    }

    fn reject_during_scan(&self) -> crate::Result<()> {
        if ACTIVE_SCANS.with(|scans| scans.borrow().contains(&Arc::as_ptr(&self.data_builder))) {
            Err(Error::generic(
                "synchronous PollWatcher calls are not allowed from its scan callbacks",
            ))
        } else {
            Ok(())
        }
    }

    fn run(&self, rx: Receiver<PollMessage>) -> crate::Result<()> {
        let watches = Arc::clone(&self.watches);
        let data_builder_arc = Arc::clone(&self.data_builder);
        let want_to_stop = Arc::clone(&self.want_to_stop);
        let delay = self.delay;
        let queue = ClosePollQueue(Arc::clone(&self.poll_queue));

        thread::Builder::new()
            .name("notify-rs poll loop".to_string())
            .spawn(move || {
                let queue = queue;
                // do an immediate first scan, then sleep `delay` between subsequent scans.
                let mut first_auto_scan = true;

                loop {
                    if want_to_stop.load(Ordering::SeqCst) {
                        break;
                    }

                    let msg = match delay {
                        Some(_delay) if first_auto_scan => {
                            first_auto_scan = false;
                            None
                        }
                        Some(delay) => match rx.recv_timeout(delay) {
                            Ok(msg) => Some(msg),
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        },
                        None => match rx.recv() {
                            Ok(msg) => Some(msg),
                            Err(_) => break,
                        },
                    };

                    if matches!(msg, Some(PollMessage::Poll)) {
                        // A request racing with the scan itself must get another scan.
                        queue.0.store(IDLE, Ordering::Release);
                    }

                    // HINT: Make sure always lock in the same order to avoid deadlock.
                    let scan_res = {
                        let mut watches = watches.lock().unwrap_or_else(|e| e.into_inner());
                        let data_builder =
                            data_builder_arc.lock().unwrap_or_else(|e| e.into_inner());
                        let _scan = ScanGuard::enter(&data_builder_arc);
                        for watch_data in watches.values_mut() {
                            watch_data.rescan(&data_builder);
                        }

                        Ok(())
                    };

                    // Acknowledge poll requests after a poll cycle has finished.
                    if let Some(PollMessage::PollAndWait(done)) = msg {
                        let _ = done.send(scan_res);
                    }
                }
            })?;
        Ok(())
    }

    /// Watch a path location.
    ///
    /// Return `Err(_)` if the path cannot be watched, e.g. because it does not
    /// exist or its metadata cannot be read.
    fn watch_inner(&mut self, path: &Path, config: crate::WatchPathConfig) -> crate::Result<()> {
        self.reject_during_scan()?;
        let watch_path = WatchPath::new(path, config.user_data())?;

        // HINT: Make sure always lock in the same order to avoid deadlock.
        let mut watches = self.watches.lock().unwrap_or_else(|e| e.into_inner());
        let data_builder = self.data_builder.lock().unwrap_or_else(|e| e.into_inner());
        let _scan = ScanGuard::enter(&self.data_builder);

        let watch_data = data_builder.build_watch_data(
            watch_path.clone(),
            config.recursive_mode().is_recursive(),
            self.follow_sylinks,
        )?;

        watches.insert(watch_path.absolute, watch_data);

        Ok(())
    }

    /// Unwatch a path.
    ///
    /// Return `Err(_)` if given path has't be monitored.
    fn unwatch_inner(&mut self, path: &Path) -> crate::Result<()> {
        self.reject_during_scan()?;
        let path = absolute_path(path)?;

        self.watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&path)
            .map(|_| ())
            .ok_or_else(crate::Error::watch_not_found)
    }
}

impl Watcher for PollWatcher {
    /// Create a new [`PollWatcher`].
    fn new<F: EventHandler>(event_handler: F, config: Config) -> crate::Result<Self> {
        Self::new(event_handler, config)
    }

    fn watch(&mut self, path: &Path, recursive_mode: RecursiveMode) -> crate::Result<()> {
        self.watch_with(path, crate::WatchPathConfig::new(recursive_mode))
    }

    fn watch_with(&mut self, path: &Path, config: crate::WatchPathConfig) -> crate::Result<()> {
        let user_data = config.user_data();
        self.watch_inner(path, config)
            .map_err(|err| err.set_user_data_opt(user_data))
    }

    fn unwatch(&mut self, path: &Path) -> crate::Result<()> {
        self.unwatch_inner(path)
    }

    fn watched_paths(&self) -> crate::Result<Vec<crate::WatchedPath>> {
        self.reject_during_scan()?;
        let watches = self.watches.lock().unwrap_or_else(|e| e.into_inner());
        Ok(watches
            .values()
            .map(|watch| {
                crate::WatchedPath::new(
                    watch.requested_root().to_path_buf(),
                    watch.recursive_mode(),
                )
            })
            .collect())
    }

    fn kind() -> crate::WatcherKind {
        crate::WatcherKind::PollWatcher
    }
}

impl Drop for PollWatcher {
    fn drop(&mut self) {
        self.want_to_stop.store(true, Ordering::Relaxed);
    }
}
