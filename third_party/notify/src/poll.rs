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

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::{
        ErrorKind, Event, WatchPathConfig,
        event::{CreateKind, DataChange, EventKind, ModifyKind, RemoveKind},
    };
    use std::{
        fs::{self, File, FileTimes, OpenOptions},
        io,
        os::windows::fs::{OpenOptionsExt, symlink_dir},
        sync::mpsc,
        time::{SystemTime, UNIX_EPOCH},
    };

    const WAIT: Duration = Duration::from_secs(5);

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            Self::under(&std::env::temp_dir())
        }

        fn for_relative_watch() -> Self {
            // A relative path cannot reach a fixture on a different Windows drive.
            let cwd = std::env::current_dir().unwrap();
            let temp = std::env::temp_dir();
            let base = if cwd.components().next() == temp.components().next() {
                &temp
            } else {
                &cwd
            };
            Self::under(base)
        }

        fn under(base: &Path) -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            loop {
                let unique = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos();
                let path = base.join(format!(
                    "notify-poll-{}-{unique}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed),
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("failed to create test fixture: {e}"),
                }
            }
        }

        fn requested(&self) -> PathBuf {
            let cwd = std::env::current_dir().unwrap();
            let (up, relative) = cwd
                .ancestors()
                .enumerate()
                .find_map(|(up, parent)| self.0.strip_prefix(parent).ok().map(|rel| (up, rel)))
                .expect("fixture and checkout are on the same drive");
            let mut requested = PathBuf::new();
            for _ in 0..up {
                requested.push("..");
            }
            requested.join(relative)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn watch_config(mode: RecursiveMode, user_data: u64) -> WatchPathConfig {
        WatchPathConfig::new(mode).with_user_data(user_data)
    }

    fn set_mtime(path: &Path, time: SystemTime) {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
        };

        OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(time))
            .unwrap();
    }

    fn make_dir_link(target: &Path, link: &Path) {
        // An ordinary Windows junction exercises the same nonfollowed kind transition when
        // symlink creation requires elevation that this user does not have.
        if let Err(e) = symlink_dir(target, link) {
            assert_eq!(e.raw_os_error(), Some(1314), "symlink_dir failed: {e}");
            let output = std::process::Command::new("cmd.exe")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
    }

    fn results_for(rx: &mpsc::Receiver<crate::Result<Event>>, path: &Path) -> Vec<EventKind> {
        rx.try_iter()
            .filter_map(|result| {
                let event = result.unwrap();
                (event.paths == [path]).then_some(event.kind)
            })
            .collect()
    }

    #[test]
    fn incomplete_directory_preserves_children_and_keeps_native_error() {
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

        let fixture = Fixture::for_relative_watch();
        let dir = fixture.0.join("incomplete");
        fs::create_dir(&dir).unwrap();
        let retained = dir.join("retained.txt");
        let removed = fixture.0.join("removed.txt");
        fs::write(&retained, b"a").unwrap();
        fs::write(&removed, b"b").unwrap();

        let requested = fixture.requested();
        let (tx, rx) = mpsc::channel();
        let mut watcher = PollWatcher::new(
            tx,
            Config::default()
                .with_manual_polling()
                .with_follow_symlinks(false),
        )
        .unwrap();
        watcher
            .watch_with(&requested, watch_config(RecursiveMode::Recursive, 41))
            .unwrap();

        let exclusive = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&dir)
            .unwrap();
        let native_error = fs::read_dir(&dir).unwrap_err().raw_os_error().unwrap();
        fs::remove_file(removed).unwrap();
        watcher.poll_blocking().unwrap();

        let (mut reported_error, mut genuine_removal) = (false, false);
        for result in rx.try_iter() {
            match result {
                Err(e) => {
                    assert_eq!(e.paths, [requested.join("incomplete")]);
                    assert_eq!(e.user_data(), Some(41));
                    assert!(
                        matches!(e.kind, ErrorKind::Io(e) if e.raw_os_error() == Some(native_error))
                    );
                    reported_error = true;
                }
                Ok(e) => {
                    assert!(
                        !e.paths
                            .contains(&requested.join("incomplete").join("retained.txt"))
                    );
                    genuine_removal |= e.paths == [requested.join("removed.txt")]
                        && e.kind == EventKind::Remove(RemoveKind::File)
                        && e.user_data() == Some(41);
                }
            }
        }
        assert!(reported_error && genuine_removal);
        drop(exclusive);

        watcher.poll_blocking().unwrap();
        assert!(retained.is_file());
        assert!(results_for(&rx, &requested.join("incomplete").join("retained.txt")).is_empty());
        fs::remove_file(&retained).unwrap();
        watcher.poll_blocking().unwrap();
        assert_eq!(
            results_for(&rx, &requested.join("incomplete").join("retained.txt")),
            [EventKind::Remove(RemoveKind::File)]
        );
    }

    #[test]
    fn failed_hash_preserves_verified_baseline_and_reports_sharing_violation() {
        let fixture = Fixture::new();
        let file = fixture.0.join("hash.txt");
        fs::write(&file, b"aaaa").unwrap();
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut watcher = PollWatcher::new(
            tx,
            Config::default()
                .with_manual_polling()
                .with_compare_contents(true),
        )
        .unwrap();
        watcher
            .watch_with(&file, watch_config(RecursiveMode::NonRecursive, 42))
            .unwrap();

        fs::write(&file, b"bbbb").unwrap();
        set_mtime(&file, modified);
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), modified);
        let exclusive = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&file)
            .unwrap();
        let raw = File::open(&file).unwrap_err().raw_os_error().unwrap();
        watcher.poll_blocking().unwrap();

        let error = rx.try_recv().unwrap().unwrap_err();
        assert_eq!(error.paths, [file.clone()]);
        assert_eq!(error.user_data(), Some(42));
        assert!(matches!(error.kind, ErrorKind::Io(e) if e.raw_os_error() == Some(raw)));
        assert!(rx.try_recv().is_err());
        drop(exclusive);

        watcher.poll_blocking().unwrap();
        assert_eq!(
            results_for(&rx, &file),
            [EventKind::Modify(ModifyKind::Data(DataChange::Any))]
        );
        watcher.poll_blocking().unwrap();
        assert!(rx.try_recv().is_err());

        set_mtime(&file, modified + Duration::from_secs(2));
        watcher.poll_blocking().unwrap();
        assert_eq!(
            results_for(&rx, &file),
            [EventKind::Modify(ModifyKind::Metadata(
                crate::event::MetadataKind::WriteTime
            ))]
        );
    }

    #[test]
    fn same_mtime_directory_to_symlink_is_remove_then_create() {
        let fixture = Fixture::new();
        let watched = fixture.0.join("watch");
        let replacement = fixture.0.join("replacement");
        let entry = watched.join("entry");
        fs::create_dir(&watched).unwrap();
        fs::create_dir(&replacement).unwrap();
        fs::create_dir(&entry).unwrap();
        fs::write(entry.join("old-child"), b"old").unwrap();
        fs::write(replacement.join("outside-child"), b"outside").unwrap();
        let modified = UNIX_EPOCH + Duration::from_secs(1_730_000_000);
        set_mtime(&entry, modified);
        let (tx, rx) = mpsc::channel();
        let mut watcher = PollWatcher::new(
            tx,
            Config::default()
                .with_manual_polling()
                .with_follow_symlinks(false),
        )
        .unwrap();
        watcher.watch(&watched, RecursiveMode::Recursive).unwrap();

        fs::remove_dir_all(&entry).unwrap();
        make_dir_link(&replacement, &entry);
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_WRITE_ATTRIBUTES,
        };
        OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&entry)
            .unwrap()
            .set_times(FileTimes::new().set_modified(modified))
            .unwrap();
        assert_eq!(
            fs::symlink_metadata(&entry).unwrap().modified().unwrap(),
            modified
        );
        watcher.poll_blocking().unwrap();

        let events: Vec<_> = rx.try_iter().map(Result::unwrap).collect();
        let at = |path: &Path| {
            events
                .iter()
                .filter(|e| e.paths == [path])
                .map(|e| e.kind)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            at(&entry),
            [
                EventKind::Remove(RemoveKind::Folder),
                EventKind::Create(CreateKind::Other)
            ]
        );
        assert_eq!(
            at(&entry.join("old-child")),
            [EventKind::Remove(RemoveKind::File)]
        );
        assert!(at(&entry.join("outside-child")).is_empty());
    }

    #[test]
    fn symlink_loop_error_keeps_requested_path_and_user_data() {
        let fixture = Fixture::for_relative_watch();
        let (tx, rx) = mpsc::channel();
        let mut watcher = PollWatcher::new(tx, Config::default().with_manual_polling()).unwrap();
        let requested = fixture.requested();
        watcher
            .watch_with(&requested, watch_config(RecursiveMode::Recursive, 43))
            .unwrap();
        let link = fixture.0.join("loop");
        make_dir_link(&fixture.0, &link);
        watcher.poll_blocking().unwrap();
        // Remove the test link itself, not the directory it points to.
        fs::remove_dir(&link).unwrap();

        let errors: Vec<_> = rx.try_iter().filter_map(Result::err).collect();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].paths, [requested.join("loop")]);
        assert_eq!(errors[0].user_data(), Some(43));
        assert!(matches!(&errors[0].kind, ErrorKind::Generic(message) if message.contains("loop")));
    }

    #[test]
    fn hashing_a_path_replaced_during_the_initial_callback_reports_open_failure() {
        let fixture = Fixture::new();
        let file = fixture.0.join("replaced");
        fs::write(&file, b"plain file").unwrap();
        let (tx, rx) = mpsc::channel();
        let path = file.clone();
        let mut watcher = PollWatcher::with_initial_scan(
            tx,
            Config::default()
                .with_manual_polling()
                .with_compare_contents(true),
            move |event: ScanEvent| {
                let entry = event.unwrap();
                assert_eq!(entry, path);
                assert!(ACTIVE_SCANS.with(|scans| !scans.borrow().is_empty()));
                fs::remove_file(&path).unwrap();
                fs::create_dir(&path).unwrap();
            },
        )
        .unwrap();
        watcher.watch(&file, RecursiveMode::NonRecursive).unwrap();
        assert_eq!(rx.try_recv().unwrap().unwrap_err().paths, [file.clone()]);
        watcher.poll_blocking().unwrap();
        assert_eq!(
            results_for(&rx, &file),
            [
                EventKind::Remove(RemoveKind::File),
                EventKind::Create(CreateKind::Folder)
            ]
        );
    }

    #[test]
    fn worker_callback_rejects_reentrancy_but_can_request_another_poll() {
        let fixture = Fixture::new();
        let handle = Arc::new(Mutex::new(None::<PollWatcher>));
        let callback_handle = Arc::downgrade(&handle);
        let (callbacks, calls) = mpsc::channel();
        let mut watcher = PollWatcher::new(
            move |event: crate::Result<Event>| {
                if let Ok(event) = event
                    && event.kind == EventKind::Create(CreateKind::File)
                {
                    let callback_handle = callback_handle.upgrade().unwrap();
                    let mut callback_watcher = callback_handle.lock().unwrap();
                    let watcher = callback_watcher.as_mut().unwrap();
                    let rejection = watcher.reject_during_scan();
                    assert!(rejection.is_err()); // Do not attempt reentry without the callback guard.
                    callbacks
                        .send((
                            watcher.watched_paths().unwrap_err().to_string(),
                            watcher.poll_blocking().unwrap_err().to_string(),
                            watcher
                                .watch(&event.paths[0], RecursiveMode::NonRecursive)
                                .unwrap_err()
                                .to_string(),
                            watcher.unwatch(&event.paths[0]).unwrap_err().to_string(),
                            watcher.poll().is_ok(),
                        ))
                        .unwrap();
                }
            },
            Config::default().with_manual_polling(),
        )
        .unwrap();
        watcher
            .watch(&fixture.0, RecursiveMode::NonRecursive)
            .unwrap();
        *handle.lock().unwrap() = Some(watcher);
        fs::write(fixture.0.join("trigger"), b"x").unwrap();
        handle.lock().unwrap().as_ref().unwrap().poll().unwrap();

        let (watched_paths, poll_blocking, watch, unwatch, request_accepted) =
            calls.recv_timeout(WAIT).unwrap();
        for error in [watched_paths, poll_blocking, watch, unwatch] {
            assert!(error.contains("scan callbacks"));
        }
        assert!(request_accepted);
        let watcher = handle.lock().unwrap().take().unwrap();
        watcher.poll_blocking().unwrap();
        assert_eq!(watcher.watched_paths().unwrap().len(), 1);
    }

    #[test]
    fn manual_burst_runs_one_followup_and_does_not_consume_blocking_request() {
        let fixture = Fixture::new();
        let file = fixture.0.join("locked.txt");
        fs::write(&file, b"contents").unwrap();
        let (scan_tx, scans) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let mut first = true;
        let config = Config::default()
            .with_compare_contents(true)
            .with_poll_interval(Duration::ZERO);
        assert_eq!(config.poll_interval(), None);
        let mut watcher = PollWatcher::new(
            move |result: crate::Result<Event>| {
                if result.is_err() {
                    scan_tx.send(()).unwrap();
                    if std::mem::take(&mut first) {
                        wait.recv_timeout(WAIT).unwrap();
                    }
                }
            },
            config,
        )
        .unwrap();
        watcher.watch(&file, RecursiveMode::NonRecursive).unwrap();
        let _exclusive = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&file)
            .unwrap();
        watcher.poll().unwrap();
        scans.recv_timeout(WAIT).unwrap();

        for _ in 0..256 {
            watcher.poll().unwrap();
        }
        release.send(()).unwrap();
        watcher.poll_blocking().unwrap();
        assert_eq!(scans.try_iter().count(), 2);
    }

    #[test]
    fn positive_interval_still_scans_without_manual_requests() {
        let fixture = Fixture::new();
        let (tx, rx) = mpsc::channel();
        let mut watcher = PollWatcher::new(
            tx,
            Config::default().with_poll_interval(Duration::from_millis(20)),
        )
        .unwrap();
        watcher
            .watch_with(&fixture.0, watch_config(RecursiveMode::NonRecursive, 18))
            .unwrap();
        let file = fixture.0.join("timer");
        fs::write(&file, b"new").unwrap();
        let until = std::time::Instant::now() + WAIT;
        loop {
            let event = rx
                .recv_timeout(until.saturating_duration_since(std::time::Instant::now()))
                .unwrap()
                .unwrap();
            if event.paths == [file.clone()] {
                assert_eq!(event.kind, EventKind::Create(CreateKind::File));
                assert_eq!(event.user_data(), Some(18));
                break;
            }
        }
    }

    #[test]
    fn overlapping_watches_keep_separate_baselines_paths_and_user_data() {
        let fixture = Fixture::for_relative_watch();
        let child = fixture.0.join("child");
        let file = child.join("file");
        fs::create_dir(&child).unwrap();
        fs::write(&file, b"a").unwrap();
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        let requested = fixture.requested();
        let (tx, rx) = mpsc::channel();
        let mut watcher = PollWatcher::new(
            tx,
            Config::default()
                .with_manual_polling()
                .with_compare_contents(true),
        )
        .unwrap();
        watcher
            .watch_with(&requested, watch_config(RecursiveMode::Recursive, 11))
            .unwrap();
        fs::write(&file, b"b").unwrap();
        set_mtime(&file, modified);
        watcher
            .watch_with(&child, watch_config(RecursiveMode::NonRecursive, 22))
            .unwrap();

        let data_changes = || {
            let mut events = rx
                .try_iter()
                .map(Result::unwrap)
                .filter(|e| e.kind == EventKind::Modify(ModifyKind::Data(DataChange::Any)))
                .map(|e| (e.user_data().unwrap(), e.paths))
                .collect::<Vec<_>>();
            events.sort();
            events
        };
        let outer_path = requested.join("child").join("file");
        watcher.poll_blocking().unwrap();
        assert_eq!(data_changes(), [(11, vec![outer_path.clone()])]);

        fs::write(&file, b"c").unwrap();
        set_mtime(&file, modified);
        watcher.poll_blocking().unwrap();
        assert_eq!(
            data_changes(),
            [(11, vec![outer_path.clone()]), (22, vec![file.clone()])]
        );

        watcher.unwatch(&child).unwrap();
        fs::write(&file, b"d").unwrap();
        set_mtime(&file, modified);
        watcher.poll_blocking().unwrap();
        assert_eq!(data_changes(), [(11, vec![outer_path])]);
    }
}
