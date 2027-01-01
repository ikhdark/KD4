//! Owns which programs run inside of a job and how each of them ends, as Windows reports it from
//! before the first one runs.

use std::collections::HashMap;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::FromRawHandle;
use std::os::windows::io::OwnedHandle;
use std::os::windows::io::RawHandle;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::Weak;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::IO::CreateIoCompletionPort;
use windows_sys::Win32::System::IO::GetQueuedCompletionStatus;
use windows_sys::Win32::System::IO::PostQueuedCompletionStatus;
use windows_sys::Win32::System::JobObjects::JOBOBJECT_ASSOCIATE_COMPLETION_PORT;
use windows_sys::Win32::System::JobObjects::JobObjectAssociateCompletionPortInformation;
use windows_sys::Win32::System::JobObjects::SetInformationJobObject;
use windows_sys::Win32::System::SystemServices::JOB_OBJECT_MSG_ABNORMAL_EXIT_PROCESS;
use windows_sys::Win32::System::SystemServices::JOB_OBJECT_MSG_EXIT_PROCESS;
use windows_sys::Win32::System::SystemServices::JOB_OBJECT_MSG_NEW_PROCESS;
use windows_sys::Win32::System::Threading::INFINITE;

use super::process_details::ProcessDetails;
use super::process_details::ProcessView;

/// A build can start many compilers. What comes after this many is not listed.
const MAX_PROGRAMS: usize = 4_096;
/// A process is reported while Windows still sets it up.
const DETAIL_TRIES: usize = 20;
const TRY_AGAIN: Duration = Duration::from_millis(1);
const MAX_WAIT: Duration = Duration::from_millis(500);
/// Marks a message of this process instead of a job.
const OWN_KEY: usize = 0;

/// A program of a command, started by it or by another of its programs.
#[derive(Clone, Debug)]
pub struct StartedProgram {
    pub details: Arc<ProcessDetails>,
    /// When it ended and with which exit code.
    pub end: Option<(SystemTime, i32)>,
}

struct Entry {
    program: StartedProgram,
    /// Until its end is known.
    view: Option<ProcessView>,
}

impl Entry {
    fn look(&mut self) {
        if let Some(end) = self.view.as_ref().and_then(ProcessView::end) {
            self.program.end = Some(end);
            self.view = None;
        }
    }
}

/// The programs of one job, in the order of their start.
#[derive(Default)]
pub struct JobPrograms {
    entries: Mutex<Vec<Entry>>,
    on_change: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl std::fmt::Debug for JobPrograms {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobPrograms").finish_non_exhaustive()
    }
}

impl JobPrograms {
    fn entries(&self) -> MutexGuard<'_, Vec<Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Calls this after every start and end from now on. It runs on the thread that serves all jobs,
    /// so it only passes the news on. The first caller stays.
    pub fn on_change(&self, report: impl Fn() + Send + Sync + 'static) {
        let _ = self.on_change.set(Box::new(report));
    }

    /// All programs so far. Waits for what Windows has already reported, so call it on a blocking
    /// thread.
    pub fn all(&self) -> Vec<StartedProgram> {
        if let Some(reports) = REPORTS.as_ref() {
            reports.catch_up();
        }
        self.listed()
    }

    /// The programs whose start was already handled. Does not wait, so the newest can be missing.
    pub fn listed(&self) -> Vec<StartedProgram> {
        let mut entries = self.entries();
        entries.iter_mut().for_each(Entry::look);
        entries.iter().map(|entry| entry.program.clone()).collect()
    }

    fn started(&self, id: u32) {
        let Some(view) = ProcessView::open(id) else { return };
        let details = (0..DETAIL_TRIES).find_map(|attempt| {
            if attempt > 0 {
                std::thread::sleep(TRY_AGAIN);
            }
            view.details()
        });
        let Some(details) = details else { return };
        let mut entries = self.entries();
        if entries.len() < MAX_PROGRAMS {
            let program = StartedProgram { details: Arc::new(details), end: None };
            entries.push(Entry { program, view: Some(view) });
        }
    }

    fn ended(&self, id: u32) {
        let mut entries = self.entries();
        let is_it = |entry: &&mut Entry| entry.program.details.id == id && entry.view.is_some();
        if let Some(entry) = entries.iter_mut().rev().find(is_it) {
            entry.look();
        }
    }
}

/// One port and one thread serve all jobs.
struct Reports {
    port: OwnedHandle,
    next_key: AtomicUsize,
    jobs: Mutex<HashMap<usize, Weak<JobPrograms>>>,
    /// The newest own message that was sent, and the newest one that was read.
    sent: Mutex<usize>,
    read: Mutex<usize>,
    has_read: Condvar,
}

static REPORTS: LazyLock<Option<Arc<Reports>>> = LazyLock::new(Reports::start);

/// Starts to watch a job. The programs that it already has are not known.
pub(super) fn watch(job: RawHandle) -> Option<Arc<JobPrograms>> {
    REPORTS.as_ref()?.watch(job)
}

impl Reports {
    fn start() -> Option<Arc<Self>> {
        // SAFETY: this asks for a new port of its own, and the result is checked before it is owned.
        let port = unsafe {
            let port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, std::ptr::null_mut(), 0, 1);
            (!port.is_null()).then(|| OwnedHandle::from_raw_handle(port.cast()))?
        };
        let reports = Arc::new(Self {
            port,
            next_key: AtomicUsize::new(OWN_KEY + 1),
            jobs: Mutex::default(),
            sent: Mutex::default(),
            read: Mutex::default(),
            has_read: Condvar::new(),
        });
        let reader = Arc::clone(&reports);
        let thread = std::thread::Builder::new().name("codex-job-programs".into()).spawn(move || reader.read_all());
        thread.ok().map(|_| reports)
    }

    fn jobs(&self) -> MutexGuard<'_, HashMap<usize, Weak<JobPrograms>>> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn watch(&self, job: RawHandle) -> Option<Arc<JobPrograms>> {
        let programs = Arc::new(JobPrograms::default());
        // Never the key of an earlier job, whose last messages can still come.
        let key = self.next_key.fetch_add(1, Ordering::Relaxed);
        {
            let mut jobs = self.jobs();
            jobs.retain(|_, programs| programs.strong_count() > 0);
            jobs.insert(key, Arc::downgrade(&programs));
        }
        let port = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
            CompletionKey: key as *mut _,
            CompletionPort: self.port.as_raw_handle().cast(),
        };
        // SAFETY: the caller owns the job, and the structure lives through the call.
        let is_watched = unsafe {
            SetInformationJobObject(
                job.cast(),
                JobObjectAssociateCompletionPortInformation,
                (&raw const port).cast(),
                size_of_val(&port) as u32,
            )
        };
        (is_watched != 0).then_some(programs)
    }

    fn read_all(&self) {
        loop {
            let (mut message, mut key, mut value) = (0, 0, std::ptr::null_mut());
            // SAFETY: the port is open and the three places can be written. `value` is no address
            // here: a job puts a process id into it, and this process a number of its own.
            let is_read = unsafe {
                GetQueuedCompletionStatus(self.port.as_raw_handle().cast(), &mut message, &mut key, &mut value, INFINITE)
            };
            if is_read == 0 && value.is_null() {
                return;
            }
            let value = value as usize;
            if key == OWN_KEY {
                *self.read.lock().unwrap_or_else(PoisonError::into_inner) = value;
                self.has_read.notify_all();
                continue;
            }
            let programs = self.jobs().get(&key).and_then(Weak::upgrade);
            let (Some(programs), Ok(process)) = (programs, u32::try_from(value)) else { continue };
            match message {
                JOB_OBJECT_MSG_NEW_PROCESS => programs.started(process),
                JOB_OBJECT_MSG_EXIT_PROCESS | JOB_OBJECT_MSG_ABNORMAL_EXIT_PROCESS => programs.ended(process),
                _ => continue,
            }
            if let Some(report) = programs.on_change.get() {
                report();
            }
        }
    }

    /// Returns once everything has been read that was sent before.
    fn catch_up(&self) {
        let number = {
            let mut sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
            *sent += 1;
            // SAFETY: the port is open, and nobody follows the number as an address.
            let is_sent = unsafe {
                PostQueuedCompletionStatus(self.port.as_raw_handle().cast(), 0, OWN_KEY, *sent as *const _)
            };
            if is_sent == 0 {
                return;
            }
            *sent
        };
        let read = self.read.lock().unwrap_or_else(PoisonError::into_inner);
        drop(self.has_read.wait_timeout_while(read, MAX_WAIT, |read| *read < number));
    }
}