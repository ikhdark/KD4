//! Watcher implementation for Windows' directory management APIs
//!
//! For more information see [ReadDirectoryChangesW] and [ReadDirectoryChangesExW].
//!
//! Extended information is opt-in through [`Config::with_windows_extended_information`].
//! Verbatim and device namespace paths retain their separators even when slash
//! formatting is requested. A watcher cannot synchronously control or query
//! itself from its event handler. An unwinding handler panic stops that watcher.
//!
//! [ReadDirectoryChangesW]: https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-readdirectorychangesw
//! [ReadDirectoryChangesExW]: https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-readdirectorychangesexw

use crate::paths::{WatchPath, absolute_path};
use crate::{BoundSender, Config, Receiver, Sender, bounded, unbounded};
use crate::{
    Error, EventHandler, RecursiveMode, Result, WatchedPath, Watcher, WindowsPathSeparatorStyle,
};
use crate::{WatcherKind, event::*};
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::raw::c_void;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::ptr;
use std::rc::Rc;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_NOTIFY_ENUM_DIR, ERROR_SUCCESS, FARPROC, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED,
    FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME, FILE_ATTRIBUTE_DIRECTORY,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SECURITY,
    FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_EXTENDED_INFORMATION, FILE_NOTIFY_INFORMATION,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO, FileStandardInfo,
    FindClose, FindFirstFileW, GetFileInformationByHandleEx, OPEN_EXISTING, ReadDirectoryChangesW,
    ReadDirectoryNotifyExtendedInformation, WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::IO::{CancelIo, LPOVERLAPPED_COMPLETION_ROUTINE, OVERLAPPED};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Threading::{
    CreateSemaphoreW, INFINITE, ReleaseSemaphore, WaitForSingleObjectEx,
};

// 64 KiB is also the largest buffer supported for network directories.
const BUF_SIZE: u32 = 65536;

// Do not import ReadDirectoryChangesExW: an unconditional DLL import prevents applications
// from starting on Windows versions without it, even when extended information is disabled.
type ReadDirectoryChangesExFn = unsafe extern "system" fn(
    HANDLE,
    *mut c_void,
    u32,
    windows_sys::core::BOOL,
    u32,
    *mut u32,
    *mut OVERLAPPED,
    LPOVERLAPPED_COMPLETION_ROUTINE,
    i32,
) -> windows_sys::core::BOOL;

fn lookup_read_directory_changes_ex() -> FARPROC {
    unsafe {
        let module = GetModuleHandleW(windows_sys::w!("kernel32.dll"));
        if module.is_null() {
            return None;
        }
        GetProcAddress(module, windows_sys::s!("ReadDirectoryChangesExW"))
    }
}

fn resolve_extended_information(enabled: bool) -> Result<Option<ReadDirectoryChangesExFn>> {
    if !enabled {
        return Ok(None);
    }
    let address = lookup_read_directory_changes_ex().ok_or_else(|| {
        Error::io(io::Error::new(
            io::ErrorKind::Unsupported,
            "ReadDirectoryChangesExW is unavailable; extended information requires Windows 10 1709 / Windows Server 2019 or later",
        ))
    })?;
    // SAFETY: the production lookup resolves the named Windows API with this signature.
    Ok(Some(unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, ReadDirectoryChangesExFn>(
            address,
        )
    }))
}

fn read_buffer() -> Box<[u32]> {
    // Both APIs require a DWORD-aligned buffer.
    vec![0; BUF_SIZE as usize / size_of::<u32>()].into_boxed_slice()
}

#[derive(Clone, Copy)]
enum SeparatorStyle {
    Slash,
    Backslash,
}

impl SeparatorStyle {
    fn resolve(configured_style: WindowsPathSeparatorStyle, path: &Path) -> Self {
        match configured_style {
            WindowsPathSeparatorStyle::Auto => Self::from_path(path),
            WindowsPathSeparatorStyle::Slash => Self::Slash,
            WindowsPathSeparatorStyle::Backslash => Self::Backslash,
        }
    }

    fn from_path(path: &Path) -> Self {
        let mut has_forward_slash = false;
        let mut has_backslash = false;

        for ch in path.as_os_str().encode_wide() {
            if ch == '/' as u16 {
                has_forward_slash = true;
            } else if ch == '\\' as u16 {
                has_backslash = true;
            }

            if has_forward_slash && has_backslash {
                return Self::Backslash;
            }
        }

        if has_forward_slash {
            Self::Slash
        } else {
            Self::Backslash
        }
    }

    fn as_u16(self) -> u16 {
        match self {
            Self::Slash => '/' as u16,
            Self::Backslash => '\\' as u16,
        }
    }
}

fn trim_leading_separators(path: &[u16]) -> &[u16] {
    let mut start = 0;
    while start < path.len() && (path[start] == '/' as u16 || path[start] == '\\' as u16) {
        start += 1;
    }
    &path[start..]
}

fn normalize_path_separators(path: PathBuf, separator_style: SeparatorStyle) -> PathBuf {
    use std::path::{Component, Prefix};

    // Win32 bypasses ordinary separator normalization in these namespaces.
    if matches!(path.components().next(), Some(Component::Prefix(prefix))
        if prefix.kind().is_verbatim() || matches!(prefix.kind(), Prefix::DeviceNS(_)))
    {
        return path;
    }

    let separator = separator_style.as_u16();
    let mut encoded_path: Vec<u16> = path.as_os_str().encode_wide().collect();

    for ch in &mut encoded_path {
        if *ch == '/' as u16 || *ch == '\\' as u16 {
            *ch = separator;
        }
    }

    PathBuf::from(OsString::from_wide(&encoded_path))
}

struct WatchedFile {
    reported_path: PathBuf,
    requested_name: OsString,
    name: OsString,
    alternate_name: Option<OsString>,
}

impl WatchedFile {
    fn new(path: &WatchPath, separator_style: SeparatorStyle) -> Self {
        let requested_name = path.absolute.file_name().unwrap_or_default().to_os_string();
        let mut file = Self {
            reported_path: normalize_path_separators(path.requested.clone(), separator_style),
            name: requested_name.clone(),
            requested_name,
            alternate_name: None,
        };

        // Read the actual directory entry's long and short names without following
        // the final symlink. Compare those native names exactly, so case-sensitive
        // directories can still distinguish sibling entries. The cached names also
        // let removals and rename-away events match after the entry disappears.
        let encoded_path: Vec<u16> = path
            .absolute
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        let mut found = WIN32_FIND_DATAW::default();
        let lookup = unsafe { FindFirstFileW(encoded_path.as_ptr(), &mut found) };
        if lookup != INVALID_HANDLE_VALUE {
            unsafe { FindClose(lookup) };
            let from_wide = |name: &[u16]| {
                let end = name.iter().position(|&ch| ch == 0).unwrap_or(name.len());
                (end != 0).then(|| OsString::from_wide(&name[..end]))
            };
            if let Some(name) = from_wide(&found.cFileName) {
                file.name = name;
            }
            file.alternate_name = from_wide(&found.cAlternateFileName);
        }
        file
    }

    fn matches(&self, name: &OsStr) -> bool {
        self.name == name
            || self.requested_name == name
            || self.alternate_name.as_deref() == Some(name)
    }
}

// The server thread owns the watch map and all completion routines, including during
// an alertable cancellation wait. The request retains this state until its APC runs.
struct ReadData {
    watch_path: PathBuf,
    dir: PathBuf,
    reported_dir: PathBuf,
    file: Option<WatchedFile>,
    separator_style: SeparatorStyle,
    user_data: Option<u64>,
    handle: HANDLE,
    complete_sem: HANDLE,
    is_recursive: bool,
    stopping: Cell<bool>,
    request_pending: Cell<bool>,
    handler_failed: Arc<AtomicBool>,
    registration: Arc<()>,
    read_directory_changes_ex: Option<ReadDirectoryChangesExFn>,
    event_handler: Arc<Mutex<dyn EventHandler>>,
    event_kinds: EventKindMask,
    action_tx: Sender<Action>,
}

struct ReadDirectoryRequest {
    overlapped: OVERLAPPED,
    buffer: Box<[u32]>,
    data: Rc<ReadData>,
}

impl ReadData {
    fn emit(&self, mut result: Result<Event>) {
        if self.handler_failed.load(Ordering::Relaxed) {
            return;
        }
        if let Ok(event) = &mut result {
            if !event.need_rescan() && !self.event_kinds.matches(&event.kind) {
                return;
            }
            if let Some(user_data) = self.user_data {
                event.attrs.set_user_data(user_data);
            }
        }
        if let Ok(mut handler) = self.event_handler.lock()
            && let Err(payload) = catch_unwind(AssertUnwindSafe(|| handler.handle_event(result)))
        {
            self.handler_failed.store(true, Ordering::Relaxed);
            // A custom panic payload may itself panic on drop. Never run its
            // destructor from the non-unwinding system callback.
            std::mem::forget(payload);
        }
    }

    fn unwatch(&self) {
        self.stopping.set(true);
        let _ = self.action_tx.send(Action::Unwatch(
            self.watch_path.clone(),
            self.registration.clone(),
        ));
    }
}

enum Action {
    Watch(WatchPath, RecursiveMode, SeparatorStyle),
    // Internal self-unwatch from the completion callback. Match the registration, not
    // just the path: an earlier action in the queue may already have replaced it.
    Unwatch(PathBuf, Arc<()>),
    // Public `Watcher::unwatch` acks after the removed watch can no longer emit.
    UnwatchAck(PathBuf),
    GetWatchedPaths(Sender<Vec<WatchedPath>>),
    Stop,
    Configure(Config, BoundSender<Result<bool>>),
}

/// Server notifications for callers of [`ReadDirectoryChangesWatcher::create`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum MetaEvent {
    /// The server finished retiring a native watch.
    SingleWatchComplete,
    /// The server's wakeup semaphore signalled.
    WatcherAwakened,
}

struct WatchState {
    data: Rc<ReadData>,
    recursive_mode: RecursiveMode,
    reported_path: PathBuf,
}

struct ReadDirectoryChangesServer {
    tx: Sender<Action>,
    rx: Receiver<Action>,
    event_handler: Arc<Mutex<dyn EventHandler>>,
    event_kinds: EventKindMask,
    handler_failed: Arc<AtomicBool>,
    meta_tx: Option<Sender<MetaEvent>>,
    cmd_tx: Sender<Result<PathBuf>>,
    watches: HashMap<PathBuf, WatchState>,
    wakeup_sem: Arc<OwnedHandle>,
    read_directory_changes_ex: Option<ReadDirectoryChangesExFn>,
}

impl ReadDirectoryChangesServer {
    fn start(
        event_handler: Arc<Mutex<dyn EventHandler>>,
        event_kinds: EventKindMask,
        meta_tx: Option<Sender<MetaEvent>>,
        cmd_tx: Sender<Result<PathBuf>>,
        wakeup_sem: Arc<OwnedHandle>,
        read_directory_changes_ex: Option<ReadDirectoryChangesExFn>,
        handler_failed: Arc<AtomicBool>,
    ) -> Result<(Sender<Action>, thread::ThreadId)> {
        let (action_tx, action_rx) = unbounded();
        let worker = thread::Builder::new()
            .name("notify-rs windows loop".to_string())
            .spawn({
                let tx = action_tx.clone();
                move || {
                    let server = ReadDirectoryChangesServer {
                        tx,
                        rx: action_rx,
                        event_handler,
                        event_kinds,
                        handler_failed,
                        meta_tx,
                        cmd_tx,
                        watches: HashMap::new(),
                        wakeup_sem,
                        read_directory_changes_ex,
                    };
                    server.run();
                }
            })?;
        Ok((action_tx, worker.thread().id()))
    }

    fn run(mut self) {
        'running: loop {
            // Process available actions first unless a callback failed.
            loop {
                if self.handler_failed.load(Ordering::Relaxed) {
                    break 'running;
                }
                let Ok(action) = self.rx.try_recv() else {
                    break;
                };
                match action {
                    Action::Watch(path, recursive_mode, separator_style) => {
                        let res =
                            self.add_watch(path, recursive_mode.is_recursive(), separator_style);
                        let _ = self.cmd_tx.send(res);
                    }
                    Action::Unwatch(path, registration) => {
                        if self.watches.get(&path).is_some_and(|watch| {
                            Arc::ptr_eq(&watch.data.registration, &registration)
                        }) {
                            self.remove_watch(path);
                        }
                    }
                    Action::UnwatchAck(path) => {
                        let res = if self.remove_watch(path.clone()) {
                            Ok(path)
                        } else {
                            Err(Error::watch_not_found().add_path(path))
                        };
                        let _ = self.cmd_tx.send(res);
                    }
                    Action::GetWatchedPaths(tx) => {
                        let _ = tx.send(
                            self.watches
                                .values()
                                .map(|state| {
                                    WatchedPath::new(
                                        state.reported_path.clone(),
                                        state.recursive_mode,
                                    )
                                })
                                .collect(),
                        );
                    }
                    Action::Stop => break 'running,
                    Action::Configure(config, tx) => {
                        self.configure_raw_mode(config, tx);
                    }
                }
            }

            unsafe {
                // Wait with alertable flag so that the completion routine fires. No timeout:
                // every action is followed by `wakeup_server()`, and completion routines and
                // internal `Unwatch` actions run during this wait, so an idle watcher sleeps.
                let wait_result =
                    WaitForSingleObjectEx(self.wakeup_sem.as_raw_handle(), INFINITE, 1);
                if wait_result == WAIT_OBJECT_0
                    && let Some(meta_tx) = &self.meta_tx
                {
                    let _ = meta_tx.send(MetaEvent::WatcherAwakened);
                }
            }
        }
        for watch in self.watches.values() {
            stop_watch(&watch.data, self.meta_tx.as_ref());
        }
    }

    fn add_watch(
        &mut self,
        path: WatchPath,
        is_recursive: bool,
        separator_style: SeparatorStyle,
    ) -> Result<PathBuf> {
        // `Error::io_watch` reports a missing path as `ErrorKind::PathNotFound`, matching the
        // other backends.
        let metadata = match path.absolute.metadata() {
            Ok(metadata) => metadata,
            Err(err) => return Err(Error::io_watch(err).add_path(path.requested)),
        };
        if !metadata.is_dir() && !metadata.is_file() {
            return Err(
                Error::generic("Input watch path is neither a file nor a directory.")
                    .add_path(path.requested),
            );
        }

        // Keep independent native file registrations. A parent read that is reused for
        // a new file target can already contain events from before that registration.
        // A new handle plus a guarded old completion preserves the replacement boundary.
        let data = self
            .open_directory(&path, metadata.is_file(), is_recursive, separator_style)
            .map_err(|error| error.add_path(path.requested.clone()))?;
        if let Some(old) = self.watches.insert(
            path.absolute.clone(),
            WatchState {
                data,
                recursive_mode: if is_recursive {
                    RecursiveMode::Recursive
                } else {
                    RecursiveMode::NonRecursive
                },
                reported_path: path.requested,
            },
        ) {
            stop_watch(&old.data, self.meta_tx.as_ref());
        }
        Ok(path.absolute)
    }

    fn open_directory(
        &self,
        path: &WatchPath,
        watching_file: bool,
        is_recursive: bool,
        separator_style: SeparatorStyle,
    ) -> Result<Rc<ReadData>> {
        // Emulate file watching by filtering a non-recursive native parent watch.
        let (dir, reported_dir, file) = if watching_file {
            (
                path.absolute.parent().unwrap().to_path_buf(),
                path.requested
                    .parent()
                    .map_or_else(PathBuf::new, Path::to_path_buf),
                Some(WatchedFile::new(path, separator_style)),
            )
        } else {
            (path.absolute.clone(), path.requested.clone(), None)
        };
        let encoded_path: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
        let handle;
        unsafe {
            handle = CreateFileW(
                encoded_path.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_DELETE | FILE_SHARE_WRITE,
                ptr::null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            );

            if handle == INVALID_HANDLE_VALUE {
                return Err(Error::io(io::Error::last_os_error()));
            }
        }
        // Each OS directory watch gets a semaphore to signal its final completion.
        let semaphore = unsafe { CreateSemaphoreW(ptr::null_mut(), 0, 1, ptr::null_mut()) };
        if semaphore.is_null() || semaphore == INVALID_HANDLE_VALUE {
            // Capture the failure before cleanup can overwrite the last OS error.
            let err = io::Error::last_os_error();
            unsafe {
                CloseHandle(handle);
            }
            return Err(Error::io(err));
        }
        let data = Rc::new(ReadData {
            watch_path: path.absolute.clone(),
            dir,
            reported_dir,
            file,
            separator_style,
            user_data: path.user_data,
            handle,
            complete_sem: semaphore,
            is_recursive: is_recursive && !watching_file,
            stopping: Cell::new(false),
            request_pending: Cell::new(false),
            handler_failed: self.handler_failed.clone(),
            registration: Arc::new(()),
            read_directory_changes_ex: self.read_directory_changes_ex,
            event_handler: self.event_handler.clone(),
            event_kinds: self.event_kinds,
            action_tx: self.tx.clone(),
        });
        let request = Box::new(ReadDirectoryRequest {
            overlapped: OVERLAPPED::default(),
            buffer: read_buffer(),
            data: data.clone(),
        });
        if let Err(err) = start_read(request) {
            unsafe {
                CloseHandle(handle);
                CloseHandle(semaphore);
            }
            return Err(Error::io(err));
        }
        Ok(data)
    }

    fn remove_watch(&mut self, path: PathBuf) -> bool {
        let Some(watch) = self.watches.remove(&path) else {
            return false;
        };
        stop_watch(&watch.data, self.meta_tx.as_ref());
        true
    }

    fn configure_raw_mode(&mut self, _config: Config, tx: BoundSender<Result<bool>>) {
        tx.send(Ok(false))
            .expect("configuration channel disconnect");
    }
}

fn stop_watch(ws: &ReadData, meta_tx: Option<&Sender<MetaEvent>>) {
    // A successful completion may already be queued when cancellation starts. Mark the watch
    // first so that callback does not rearm ReadDirectoryChangesW with the handle closed below.
    ws.stopping.set(true);
    unsafe {
        if ws.request_pending.get() && CancelIo(ws.handle) == 0 {
            // A read may still be in flight, and its completion routine would use the directory
            // handle and release the semaphore. Neither can be closed safely, so leak them
            // (the handle, semaphore, and pending request) instead.
            log::error!("CancelIo failed; leaking the directory handle of a stopped watch");
        } else {
            // Wait for the completion to reclaim any pending request. A terminal
            // completion or failed rearm already owns no outstanding request.
            if ws.request_pending.get() {
                while WaitForSingleObjectEx(ws.complete_sem, INFINITE, 1) != WAIT_OBJECT_0 {
                    // Drain the APC queue before closing the handles (#287).
                }
            }
            // Close the handles only after the wait, so a queued completion routine never sees
            // a closed handle value, which Windows may already have reused.
            CloseHandle(ws.handle);
            CloseHandle(ws.complete_sem);
        }
    }
    if let Some(meta_tx) = meta_tx {
        let _ = meta_tx.send(MetaEvent::SingleWatchComplete);
    }
}

fn start_read(mut request: Box<ReadDirectoryRequest>) -> io::Result<()> {
    // The completed request and its buffer are reused; only OVERLAPPED state is reset.
    request.overlapped = OVERLAPPED::default();

    let flags = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_ATTRIBUTES
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_LAST_WRITE
        | FILE_NOTIFY_CHANGE_CREATION
        | FILE_NOTIFY_CHANGE_SECURITY;

    let monitor_subdir = i32::from(request.data.is_recursive);

    unsafe {
        // When using callback based async requests, we are allowed to use the hEvent member
        // for our own purposes

        let request = Box::leak(request);
        let overlapped = &raw mut request.overlapped;
        (*overlapped).hEvent = request as *mut _ as _;

        // This is using an asynchronous call with a completion routine for receiving notifications
        // An I/O completion port would probably be more performant
        let buffer = request.buffer.as_mut_ptr().cast();
        let buffer_size = std::mem::size_of_val(&*request.buffer) as u32;
        let data = &request.data;
        let ret = if let Some(read_extended) = data.read_directory_changes_ex {
            read_extended(
                data.handle,
                buffer,
                buffer_size,
                monitor_subdir,
                flags,
                ptr::null_mut(), // not used for async requests
                overlapped,
                Some(handle_event),
                ReadDirectoryNotifyExtendedInformation,
            )
        } else {
            ReadDirectoryChangesW(
                data.handle,
                buffer,
                buffer_size,
                monitor_subdir,
                flags,
                ptr::null_mut(),
                overlapped,
                Some(handle_event),
            )
        };

        if ret == 0 {
            let err = std::io::Error::last_os_error();
            // A failed submission has no completion callback; reclaim its allocation here.
            drop(Box::from_raw(request));
            return Err(err);
        }
        // The issuing thread cannot receive this APC until its next alertable wait.
        data.request_pending.set(true);
    }

    Ok(())
}

fn is_delete_pending(handle: HANDLE) -> bool {
    let mut info = FILE_STANDARD_INFO::default();
    let success = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileStandardInfo,
            &mut info as *mut _ as *mut c_void,
            std::mem::size_of_val(&info) as u32,
        )
    };
    success != 0 && info.DeletePending
}

// Windows reports discarded notification details as either a zero-byte successful completion or
// ERROR_NOTIFY_ENUM_DIR.
fn completion_rescan_event(error_code: u32, bytes_written: u32) -> Option<Event> {
    (error_code == ERROR_NOTIFY_ENUM_DIR || (error_code == ERROR_SUCCESS && bytes_written == 0))
        .then(|| Event::new(EventKind::Other).set_flag(Flag::Rescan))
}

#[derive(Debug)]
struct Notification {
    action: u32,
    attributes: Option<u32>,
    name: OsString,
}

struct NotificationHeader<'a> {
    action: u32,
    attributes: Option<u32>,
    name_bytes: &'a [u8],
}

impl NotificationHeader<'_> {
    fn into_notification(self) -> Notification {
        // SAFETY: Every u16 bit pattern is valid. align_to exposes only aligned words.
        // Borrow them only until from_wide owns the name, before the read is rearmed.
        let name = match unsafe { self.name_bytes.align_to::<u16>() } {
            ([], words, []) if cfg!(target_endian = "little") => Cow::Borrowed(words),
            // Keep accepting records at odd byte offsets.
            _ => Cow::Owned(
                self.name_bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(u16::from_le_bytes)
                    .collect(),
            ),
        };
        Notification {
            action: self.action,
            attributes: self.attributes,
            name: OsString::from_wide(trim_leading_separators(&name)),
        }
    }
}

fn invalid_notification() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid directory notification record",
    )
}

// The fixed headers end at FileName; sizeof includes a placeholder WCHAR and padding.
// Reading integers from bytes also handles the WCHAR-aligned records produced by Wine.
fn decode_notification(
    bytes: &[u8],
    extended: bool,
) -> io::Result<(NotificationHeader<'_>, &[u8])> {
    let name_offset = if extended {
        std::mem::offset_of!(FILE_NOTIFY_EXTENDED_INFORMATION, FileName)
    } else {
        std::mem::offset_of!(FILE_NOTIFY_INFORMATION, FileName)
    };
    if bytes.len() < name_offset {
        return Err(invalid_notification());
    }
    let read_u32 = |offset| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
    let next_offset = read_u32(0) as usize;
    let name_len = read_u32(name_offset - 4) as usize;
    let name_end = name_offset
        .checked_add(name_len)
        .ok_or_else(invalid_notification)?;
    if !name_len.is_multiple_of(2) || name_end > bytes.len() {
        return Err(invalid_notification());
    }
    let rest = if next_offset == 0 {
        &[][..]
    } else {
        if next_offset < name_end || next_offset >= bytes.len() {
            return Err(invalid_notification());
        }
        &bytes[next_offset..]
    };
    let notification = NotificationHeader {
        action: read_u32(4),
        attributes: extended.then(|| {
            read_u32(std::mem::offset_of!(
                FILE_NOTIFY_EXTENDED_INFORMATION,
                FileAttributes
            ))
        }),
        name_bytes: &bytes[name_offset..name_end],
    };
    Ok((notification, rest))
}

fn notification_mask(action: u32) -> EventKindMask {
    match action {
        FILE_ACTION_ADDED => EventKindMask::CREATE,
        FILE_ACTION_REMOVED => EventKindMask::REMOVE,
        // ModifyKind::Any matches any modify bit, including MODIFY_NAME.
        FILE_ACTION_MODIFIED => EventKindMask::ALL_MODIFY,
        FILE_ACTION_RENAMED_OLD_NAME | FILE_ACTION_RENAMED_NEW_NAME => EventKindMask::MODIFY_NAME,
        _ => EventKindMask::empty(),
    }
}

fn notification_kind(notification: &Notification) -> Option<EventKind> {
    let is_directory = notification
        .attributes
        .map(|attrs| attrs & FILE_ATTRIBUTE_DIRECTORY != 0);
    Some(match notification.action {
        FILE_ACTION_ADDED => EventKind::Create(match is_directory {
            Some(true) => CreateKind::Folder,
            Some(false) => CreateKind::File,
            // KD4's standard mode does not race the creating process with a metadata
            // query per create notification. The consumer handles every Create kind.
            None => CreateKind::Any,
        }),
        FILE_ACTION_REMOVED => EventKind::Remove(match is_directory {
            Some(true) => RemoveKind::Folder,
            Some(false) => RemoveKind::File,
            None => RemoveKind::Any,
        }),
        FILE_ACTION_MODIFIED => EventKind::Modify(ModifyKind::Any),
        FILE_ACTION_RENAMED_OLD_NAME => EventKind::Modify(ModifyKind::Name(RenameMode::From)),
        FILE_ACTION_RENAMED_NEW_NAME => EventKind::Modify(ModifyKind::Name(RenameMode::To)),
        _ => return None,
    })
}

fn collect_notifications(
    request: &ReadDirectoryRequest,
    bytes_written: u32,
) -> Vec<io::Result<Notification>> {
    let buffer_size = std::mem::size_of_val(&*request.buffer);
    if bytes_written as usize > buffer_size {
        return vec![Err(invalid_notification())];
    }
    // SAFETY: every byte of the DWORD buffer is initialized and bytes_written is in bounds.
    let mut bytes = unsafe {
        slice::from_raw_parts(request.buffer.as_ptr().cast::<u8>(), bytes_written as usize)
    };
    let mut pending = Vec::new();
    while !bytes.is_empty() {
        let (notification, rest) =
            match decode_notification(bytes, request.data.read_directory_changes_ex.is_some()) {
                Ok(decoded) => decoded,
                Err(error) => {
                    // Deliver any valid prefix before reporting the malformed record.
                    pending.push(Err(error));
                    break;
                }
            };
        bytes = rest;
        if !request
            .data
            .event_kinds
            .intersects(notification_mask(notification.action))
        {
            continue;
        }
        pending.push(Ok(notification.into_notification()));
    }
    pending
}

fn dispatch_notifications(
    data: &ReadData,
    pending: Vec<io::Result<Notification>>,
) -> io::Result<()> {
    for pending in pending {
        let notification = pending?;
        let Some(kind) = notification_kind(&notification) else {
            continue;
        };
        let path = if let Some(file) = &data.file {
            if !file.matches(&notification.name) {
                continue;
            }
            file.reported_path.clone()
        } else {
            normalize_path_separators(
                data.reported_dir.join(&notification.name),
                data.separator_style,
            )
        };
        log::trace!(
            "Event: path = `{}`, action = {:?}",
            path.display(),
            notification.action
        );
        data.emit(Ok(Event::new(kind).add_path(path)));
    }
    Ok(())
}

unsafe extern "system" fn handle_event(
    error_code: u32,
    bytes_written: u32,
    overlapped: *mut OVERLAPPED,
) {
    // SAFETY: start_read transfers the request to this routine exactly once. The OVERLAPPED
    // lives inside that allocation, and hEvent points back to its owning request.
    let request: Box<ReadDirectoryRequest> = unsafe { Box::from_raw((*overlapped).hEvent.cast()) };
    let data = request.data.clone();
    data.request_pending.set(false);

    // CancelIo does not change a completion that was already queued successfully. Such a callback
    // can run while stop_watch is waiting for completion; it must not rearm a stopped watch.
    if data.stopping.get() || data.handler_failed.load(Ordering::Relaxed) {
        unsafe { ReleaseSemaphore(request.data.complete_sem, 1, ptr::null_mut()) };
        return;
    }

    match error_code {
        ERROR_ACCESS_DENIED => {
            // ReadDirectoryChangesW returns ERROR_ACCESS_DENIED both when the handle
            // has been invalidated (usually because the watched dir was deleted) and
            // when access has been revoked. The path can still be visible while the
            // open directory handle keeps it delete-pending, so check both states.
            // For directory watches, emit a Remove event so consumers learn the
            // watched path is gone, matching inotify IN_DELETE_SELF (#540) and
            // FSEvents ROOT_CHANGED+ITEM_REMOVED. A file watch over that parent
            // may not have delivered the file's own removal; report its lost
            // registration instead of silently retiring it.
            if data.file.is_none()
                && (matches!(data.dir.try_exists(), Ok(false)) || is_delete_pending(data.handle))
            {
                let path =
                    normalize_path_separators(data.reported_dir.clone(), data.separator_style);
                let event = Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(path);
                data.emit(Ok(event));
            } else {
                // A new read can complete with the same denial indefinitely.
                // Retire this watch and let the caller decide if/when to reattach.
                let error = Error::io(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32))
                    .add_path(data.watch_path.clone())
                    .set_user_data_opt(data.user_data);
                data.emit(Err(error));
            }
            data.unwatch();
            return;
        }
        ERROR_SUCCESS | ERROR_NOTIFY_ENUM_DIR => {
            // Continue below to rearm the watch before classifying and delivering events.
        }
        _ => {
            // A cancellation initiated by stop_watch has already returned above.
            // An unsolicited ERROR_OPERATION_ABORTED (like any other terminal
            // completion) leaves no read pending: report the loss and retire it.
            data.unwatch();
            let error = Error::io(io::Error::from_raw_os_error(error_code as i32))
                .add_path(data.watch_path.clone())
                .set_user_data_opt(data.user_data);
            data.emit(Err(error));
            return;
        }
    }

    let rescan = completion_rescan_event(error_code, bytes_written);
    // Own the decoded names before Windows can overwrite the buffer. No handler
    // calls occur until the same request and buffer have been submitted again.
    let pending = if rescan.is_some() {
        Vec::new()
    } else {
        collect_notifications(&request, bytes_written)
    };
    let rearm_error = start_read(request).err();

    if let Some(event) = rescan {
        data.emit(Ok(event));
    } else if let Err(error) = dispatch_notifications(&data, pending) {
        // The batch is incomplete, but a successful rearm means this watch is
        // still live. Do not name a lost watch root unless rearm actually failed.
        data.emit(Err(Error::io(error).set_user_data_opt(data.user_data)));
        data.emit(Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan)));
    }

    // Lost event details and a failed rearm are separate conditions. Keep the
    // path on a rearm error so the caller can reattach the lost watch.
    if let Some(error) = rearm_error {
        let path = data.file.as_ref().map_or_else(
            || data.reported_dir.clone(),
            |file| file.reported_path.clone(),
        );
        data.emit(Err(Error::io(error)
            .add_path(path)
            .set_user_data_opt(data.user_data)));
        data.unwatch();
    }
}

/// Watcher implementation based on ReadDirectoryChanges.
///
/// Synchronous operations on this watcher return an error if called from its
/// own event handler. An unwinding handler panic stops delivery and retires all
/// its watches; later operations return an error.
#[derive(Debug)]
pub struct ReadDirectoryChangesWatcher {
    tx: Sender<Action>,
    cmd_rx: Receiver<Result<PathBuf>>,
    wakeup_sem: Arc<OwnedHandle>,
    worker_thread: thread::ThreadId,
    handler_failed: Arc<AtomicBool>,
    windows_path_separator_style: WindowsPathSeparatorStyle,
}

impl ReadDirectoryChangesWatcher {
    /// Creates a standard Windows watcher with a channel for server notifications.
    pub fn create(
        event_handler: Arc<Mutex<dyn EventHandler>>,
        event_kinds: EventKindMask,
        meta_tx: Sender<MetaEvent>,
    ) -> Result<Self> {
        Self::create_inner(
            event_handler,
            event_kinds,
            WindowsPathSeparatorStyle::Auto,
            Some(meta_tx),
            None,
        )
    }

    fn create_inner(
        event_handler: Arc<Mutex<dyn EventHandler>>,
        event_kinds: EventKindMask,
        windows_path_separator_style: WindowsPathSeparatorStyle,
        meta_tx: Option<Sender<MetaEvent>>,
        read_directory_changes_ex: Option<ReadDirectoryChangesExFn>,
    ) -> Result<ReadDirectoryChangesWatcher> {
        let (cmd_tx, cmd_rx) = unbounded();

        let wakeup_sem = unsafe { CreateSemaphoreW(ptr::null_mut(), 0, 1, ptr::null_mut()) };
        if wakeup_sem.is_null() || wakeup_sem == INVALID_HANDLE_VALUE {
            return Err(Error::io(io::Error::last_os_error()));
        }
        let wakeup_sem = Arc::new(unsafe { OwnedHandle::from_raw_handle(wakeup_sem) });

        let handler_failed = Arc::new(AtomicBool::new(false));
        let (action_tx, worker_thread) = ReadDirectoryChangesServer::start(
            event_handler,
            event_kinds,
            meta_tx,
            cmd_tx,
            wakeup_sem.clone(),
            read_directory_changes_ex,
            handler_failed.clone(),
        )?;

        Ok(ReadDirectoryChangesWatcher {
            tx: action_tx,
            cmd_rx,
            wakeup_sem,
            worker_thread,
            handler_failed,
            windows_path_separator_style,
        })
    }

    fn check_available(&self) -> Result<()> {
        if self.handler_failed.load(Ordering::Relaxed) {
            return Err(Error::generic("Windows watch event handler panicked"));
        }
        if thread::current().id() == self.worker_thread {
            return Err(Error::generic(
                "Cannot synchronously operate on a Windows watcher from its own event handler",
            ));
        }
        Ok(())
    }

    fn wakeup_server(&self) {
        // Breaks the server out of its wait state. The server waits without a timeout, so every
        // action sent to it must be followed by this call.
        unsafe {
            ReleaseSemaphore(self.wakeup_sem.as_raw_handle(), 1, ptr::null_mut());
        }
    }

    fn send_action_require_ack(&mut self, action: Action, pb: &PathBuf) -> Result<()> {
        self.tx
            .send(action)
            .map_err(|_| Error::generic("Error sending to internal channel"))?;

        // wake 'em up, we don't want to wait around for the ack
        self.wakeup_server();

        let ack_pb = self
            .cmd_rx
            .recv()
            .map_err(|_| Error::generic("Error receiving from command channel"))??;

        if pb.as_path() != ack_pb.as_path() {
            Err(Error::generic(&format!(
                "Expected ack for {:?} but got \
                 ack for {:?}",
                pb, ack_pb
            )))
        } else {
            Ok(())
        }
    }

    fn watch_inner(&mut self, path: &Path, config: crate::WatchPathConfig) -> Result<()> {
        self.check_available()?;
        let separator_style = SeparatorStyle::resolve(self.windows_path_separator_style, path);
        let pb = WatchPath::new(path, config.user_data())?;
        self.send_action_require_ack(
            Action::Watch(pb.clone(), config.recursive_mode(), separator_style),
            &pb.absolute,
        )
    }

    fn unwatch_inner(&mut self, path: &Path) -> Result<()> {
        self.check_available()?;
        let pb = absolute_path(path)?;
        self.send_action_require_ack(Action::UnwatchAck(pb.clone()), &pb)
    }

    fn watched_paths_inner(&self) -> Result<Vec<WatchedPath>> {
        self.check_available()?;
        let (tx, rx) = unbounded();
        self.tx
            .send(Action::GetWatchedPaths(tx))
            .map_err(|_| Error::generic("Error sending to internal channel"))?;
        self.wakeup_server();
        rx.recv().map_err(Error::from)
    }
}

impl Watcher for ReadDirectoryChangesWatcher {
    fn new<F: EventHandler>(event_handler: F, config: Config) -> Result<Self> {
        let read_directory_changes_ex =
            resolve_extended_information(config.windows_extended_information())?;
        let event_handler = Arc::new(Mutex::new(event_handler));
        Self::create_inner(
            event_handler,
            config.event_kinds(),
            config.windows_path_separator_style(),
            None,
            read_directory_changes_ex,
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

    fn configure(&mut self, config: Config) -> Result<bool> {
        self.check_available()?;
        let (tx, rx) = bounded(1);
        self.tx.send(Action::Configure(config, tx))?;
        self.wakeup_server();
        rx.recv()?
    }

    fn watched_paths(&self) -> Result<Vec<WatchedPath>> {
        self.watched_paths_inner()
    }

    fn kind() -> crate::WatcherKind {
        WatcherKind::ReadDirectoryChangesWatcher
    }
}

impl Drop for ReadDirectoryChangesWatcher {
    fn drop(&mut self) {
        // Send first, then wake: waking first could let the server check the queue before
        // `Stop` arrives and sleep forever. The shared handle stays valid until both
        // sides are done with it.
        let _ = self.tx.send(Action::Stop);
        self.wakeup_server();
    }
}
