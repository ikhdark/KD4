use filedescriptor::OwnedHandle;
use std::io;
use std::io::Write as _;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::FromRawHandle;
use std::os::windows::io::RawHandle;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;
use winapi::um::jobapi2::AssignProcessToJobObject;
use winapi::um::jobapi2::CreateJobObjectW;
use winapi::um::jobapi2::QueryInformationJobObject;
use winapi::um::jobapi2::SetInformationJobObject;
use winapi::um::jobapi2::TerminateJobObject;
use winapi::um::winnt::JOB_OBJECT_LIMIT_BREAKAWAY_OK;
use winapi::um::winnt::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
use winapi::um::winnt::JOBOBJECT_EXTENDED_LIMIT_INFORMATION;
use winapi::um::winnt::JOBOBJECT_BASIC_ACCOUNTING_INFORMATION;
use winapi::um::winnt::JobObjectBasicAccountingInformation;
use winapi::um::winnt::JobObjectExtendedLimitInformation;

/// Owns a Windows Job Object used to terminate a spawned process tree.
#[derive(Debug)]
pub struct JobObject {
    handle: OwnedHandle,
    // A mutex makes the state check, Job Object API call, and state update
    // atomic with respect to concurrent preserve and terminate requests.
    state: Mutex<JobState>,
    contained_root: OnceLock<crate::process_observation::ObservedProcess>,
    preservation_reconciliation: OnceLock<()>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobState {
    Active { allow_breakaway: bool },
    PreserveDescendants,
    TerminationRequested,
    Terminated,
}

struct JobCustodyDiagnostic {
    elapsed_us: u128,
    job: usize,
    phase: &'static str,
    flags: u32,
    queried: i32,
    active: u32,
}

impl JobCustodyDiagnostic {
    fn emit(self) {
        use std::sync::atomic::{AtomicU64, Ordering};

        const QUEUE_DEPTH: usize = 64;
        static DROPPED: AtomicU64 = AtomicU64::new(0);
        static SINK: OnceLock<Option<std::sync::mpsc::SyncSender<JobCustodyDiagnostic>>> =
            OnceLock::new();
        let sender = SINK.get_or_init(|| {
            let (sender, receiver) = std::sync::mpsc::sync_channel::<Self>(QUEUE_DEPTH);
            std::thread::Builder::new()
                .name("codex-job-custody-diagnostics".into())
                .spawn(move || {
                    while let Ok(record) = receiver.recv() {
                        let Self { elapsed_us, job, phase, flags, queried, active } = record;
                        let mut stderr = io::stderr().lock();
                        let dropped = DROPPED.swap(0, Ordering::Relaxed);
                        if dropped != 0 {
                            let _ = writeln!(stderr, "job_custody_diagnostic_drop count={dropped}");
                        }
                        let _ = writeln!(
                            stderr,
                            "job_custody observer_pid={} t_us={elapsed_us} job={job} phase={phase} flags={flags} query={queried} active={active}",
                            std::process::id(),
                        );
                    }
                })
                .ok()?;
            Some(sender)
        });
        // A stalled, closed, or absent diagnostics sink never holds native custody.
        if sender.as_ref().is_none_or(|sender| sender.try_send(self).is_err()) {
            DROPPED.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl JobObject {
    fn custody_diagnostic(&self, phase: &'static str, flags: u32) -> Option<JobCustodyDiagnostic> {
        if std::env::var("CODEX_SANDBOX_CUSTODY_DIAGNOSTICS").ok().as_deref() != Some("1") {
            return None;
        }
        // SAFETY: The accounting structure is valid when zeroed. This owner
        // retains both the job and the exact accounting output for the query.
        let mut accounting: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
        let queried = unsafe {
            QueryInformationJobObject(
                self.handle.as_raw_handle().cast(),
                JobObjectBasicAccountingInformation,
                std::ptr::addr_of_mut!(accounting).cast(),
                std::mem::size_of_val(&accounting) as u32,
                std::ptr::null_mut(),
            )
        };
        static ORIGIN: OnceLock<Instant> = OnceLock::new();
        Some(JobCustodyDiagnostic {
            elapsed_us: ORIGIN.get_or_init(Instant::now).elapsed().as_micros(),
            job: self.handle.as_raw_handle() as usize,
            phase,
            flags,
            queried,
            active: accounting.ActiveProcesses,
        })
    }

    /// Creates a Job Object configured to terminate all members when its last handle closes.
    /// Members may explicitly request breakaway.
    pub fn create() -> io::Result<Self> {
        Self::create_with_breakaway(true)
    }

    /// Creates a kill-on-close Job Object with descendant containment from the start.
    pub(crate) fn create_contained() -> io::Result<Self> {
        let job = Self::create_with_breakaway(false)?;
        if let Some(diagnostic) =
            job.custody_diagnostic("contained", JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)
        {
            diagnostic.emit();
        }
        Ok(job)
    }

    fn create_with_breakaway(allow_breakaway: bool) -> io::Result<Self> {
        // SAFETY: Both null arguments request the default security descriptor and an unnamed
        // job; the returned handle is checked before use.
        let handle = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateJobObjectW succeeded and returned this uniquely owned handle;
        // OwnedHandle closes it once.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle.cast()) };

        let flags = if allow_breakaway {
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK
        } else {
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        };
        Self::set_limit_flags(&handle, flags)?;

        Ok(Self {
            handle,
            state: Mutex::new(JobState::Active { allow_breakaway }),
            contained_root: OnceLock::new(),
            preservation_reconciliation: OnceLock::new(),
        })
    }

    /// The caller created or attached this root under no-breakaway containment
    /// before allowing it to execute. Never bind an already-running process.
    pub(crate) fn bind_contained_root(&self, root: &crate::process_observation::ObservedProcess) {
        let _ = self.contained_root.set(root.clone());
    }

    fn set_limit_flags(handle: &OwnedHandle, flags: u32) -> io::Result<()> {
        // SAFETY: JOBOBJECT_EXTENDED_LIMIT_INFORMATION contains integer and pointer fields that
        // all admit the zero representation.
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = flags;
        // SAFETY: handle owns the job; limits is initialized and remains writable for the exact
        // structure size passed to Windows.
        let configured = unsafe {
            SetInformationJobObject(
                handle.as_raw_handle().cast(),
                JobObjectExtendedLimitInformation,
                std::ptr::addr_of_mut!(limits).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if configured == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }


    /// Assigns a running process to this job.
    ///
    /// Assignment is not retroactive: descendants created before this call
    /// completes are not guaranteed to become members of the job.
    pub fn assign_process(&self, process_handle: RawHandle) -> io::Result<()> {
        // SAFETY: The owned job handle remains live for this call. Windows validates the opaque
        // process handle; it is not dereferenced as a Rust pointer.
        let assigned = unsafe {
            AssignProcessToJobObject(self.handle.as_raw_handle().cast(), process_handle.cast())
        };
        if assigned == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Keep descendants in this job even when a launcher requests breakaway.
    /// Call before assigning the root process.
    pub fn require_descendant_containment(&self) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("job state lock poisoned"))?;
        match *state {
            JobState::Active { allow_breakaway: false } => return Ok(()),
            JobState::Active { allow_breakaway: true } => {}
            _ => return Err(io::Error::other("job containment is no longer active")),
        }
        Self::set_limit_flags(&self.handle, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
        *state = JobState::Active { allow_breakaway: false };
        let diagnostic = self.custody_diagnostic("contained", JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE);
        drop(state);
        if let Some(diagnostic) = diagnostic {
            diagnostic.emit();
        }
        Ok(())
    }

    /// Allows contained descendants to keep running after the root exits normally.
    ///
    /// This disables kill-on-close but retains any required descendant containment,
    /// so a live descendant cannot escape later explicit cancellation. Jobs that
    /// allowed breakaway at creation retain that behavior. Calls race safely with
    /// [`Self::terminate`] under the same state lock; explicit cancellation still
    /// owns and terminates the retained job.
    pub fn preserve_descendants(&self) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("job state lock poisoned"))?;
        let flags = match *state {
            JobState::Active { allow_breakaway: true } => JOB_OBJECT_LIMIT_BREAKAWAY_OK,
            JobState::Active { allow_breakaway: false } => 0,
            JobState::PreserveDescendants
            | JobState::TerminationRequested
            | JobState::Terminated => return Ok(()),
        };

        Self::set_limit_flags(&self.handle, flags)?;
        *state = JobState::PreserveDescendants;
        let diagnostic = self.custody_diagnostic("preserved", flags);
        drop(state);
        if let Some(diagnostic) = diagnostic {
            diagnostic.emit();
        }
        Ok(())
    }

    /// Keep preservation uncertainty independent of root exit and retain a
    /// cleanup owner before the caller can release its original job handle.
    pub(crate) fn preserve_descendants_or_reconcile(self: &Arc<Self>) -> io::Result<()> {
        let result = self.preserve_descendants();
        if result.is_err() {
            self.preservation_reconciliation.get_or_init(|| {
                let job = Arc::clone(self);
                crate::process::retain_process_reconciliation(
                    "codex-tree-preserve",
                    move || match job.preserve_descendants() {
                        Ok(()) => Ok(()),
                        // If all processes have already left, the remaining
                        // kill-on-close flag cannot affect a descendant.
                        Err(_) if matches!(job.active_process_count(), Ok(0)) => Ok(()),
                        Err(error) => Err(error),
                    },
                    |error| log::error!(
                        "could not start descendant preservation reconciliation; job retained: {error}"
                    ),
                );
            });
        }
        result
    }

    pub fn termination_was_requested(&self) -> bool {
        matches!(*self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            JobState::TerminationRequested | JobState::Terminated)
    }

    pub(crate) fn active_process_count(&self) -> io::Result<u32> {
        // SAFETY: the owned job and initialized accounting storage remain live
        // for the exact structure size supplied to Windows.
        let mut accounting: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
        let queried = unsafe {
            QueryInformationJobObject(
                self.handle.as_raw_handle().cast(),
                JobObjectBasicAccountingInformation,
                std::ptr::addr_of_mut!(accounting).cast(),
                std::mem::size_of_val(&accounting) as u32,
                std::ptr::null_mut(),
            )
        };
        if queried == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(accounting.ActiveProcesses)
        }
    }

    /// Terminates the tree and confirms that the job has no active processes.
    /// A failed query or deadline is uncertainty, not a termination receipt;
    /// retain this owner for reconciliation.
    pub fn terminate(&self) -> io::Result<()> {
        let Some((requested, request)) = self.request_tree_termination()? else {
            return Ok(());
        };
        let result = request.and_then(|()| self.wait_for_empty(Instant::now() + Duration::from_secs(5)));
        // Flush sampled phases after the request and accounting. Diagnostics must
        // not delay either native operation or hold the state lock.
        if let Some(diagnostic) = requested {
            diagnostic.emit();
        }
        if let Some(diagnostic) = result? {
            diagnostic.emit();
        }
        Ok(())
    }

    /// Perform one request/status step without sleeping. The shared cleanup
    /// owner can retry later without delaying the other roots it owns.
    pub(crate) fn try_terminate(&self) -> io::Result<bool> {
        let Some((requested, request)) = self.request_tree_termination()? else {
            return Ok(true);
        };
        let result = self.active_process_count().and_then(|active| {
            if active == 0 {
                self.confirm_empty().map(|diagnostic| (true, diagnostic))
            } else {
                request.map(|()| (false, None))
            }
        });
        if let Some(diagnostic) = requested {
            diagnostic.emit();
        }
        let (empty, confirmed) = result?;
        if let Some(diagnostic) = confirmed {
            diagnostic.emit();
        }
        Ok(empty)
    }

    fn request_tree_termination(
        &self,
    ) -> io::Result<Option<(Option<JobCustodyDiagnostic>, io::Result<()>)>> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("job state lock poisoned"))?;
        match *state {
            JobState::Terminated => return Ok(None),
            JobState::PreserveDescendants => {
                Self::set_limit_flags(&self.handle, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
                *state = JobState::TerminationRequested;
            }
            JobState::Active { .. } => *state = JobState::TerminationRequested,
            JobState::TerminationRequested => {}
        }

        let requested = self.custody_diagnostic("terminate_requested", 0);
        // SAFETY: self.handle owns the live job throughout the call; the exit code is a scalar
        // and the state mutex serializes transitions.
        let terminated = unsafe {
            TerminateJobObject(self.handle.as_raw_handle().cast(), /*uExitCode*/ 1)
        };
        let request = if terminated == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        };
        Ok(Some((requested, request)))
    }

    fn confirm_empty(&self) -> io::Result<Option<JobCustodyDiagnostic>> {
        if let Some(root) = self.contained_root.get() {
            root.contained_windows_job_emptied();
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("job state lock poisoned"))?;
        *state = JobState::Terminated;
        Ok(self.custody_diagnostic("shutdown_confirmed", 0))
    }

    fn wait_for_empty(&self, deadline: Instant) -> io::Result<Option<JobCustodyDiagnostic>> {
        loop {
            let active = self.active_process_count()?;
            if active == 0 {
                return self.confirm_empty();
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, format!(
                    "shutdown uncertain: owned job still has {active} active processes"
                )));
            }
            // Job emptiness requires accounting even after a successful native
            // termination request. Do not schedule another full poll past the deadline.
            std::thread::sleep(remaining.min(Duration::from_millis(20)));
        }
    }
}

// A reaped root needs only its job for later tree cancellation. In particular,
// this does not retain ManagedRootProcess's execution-admission lease.
impl crate::process::ChildTerminator for std::sync::Arc<JobObject> {
    fn signal(&mut self, signal: crate::process::ProcessSignal) -> io::Result<()> {
        Err(crate::process::unsupported_signal(signal))
    }

    fn kill(&mut self) -> io::Result<()> {
        self.terminate()
    }

    fn try_kill(&mut self) -> Option<io::Result<()>> {
        Some(crate::process::require_tree_empty(self.try_terminate()))
    }

    fn tree_is_empty(&self) -> io::Result<bool> {
        self.active_process_count().map(|count| count == 0)
    }
}

impl AsRawHandle for JobObject {
    fn as_raw_handle(&self) -> RawHandle {
        self.handle.as_raw_handle()
    }
}

