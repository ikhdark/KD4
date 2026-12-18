use std::future::Future;
use std::io;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::time::Instant;

mod admission;

use admission::AdmissionReservation;
pub use admission::ManagedRootAdmissionReclaimerGuard;
pub use admission::ManagedRootReclaimFuture;
pub use admission::ManagedRootReclaimHook;
use admission::RootCustody;
pub use admission::install_managed_root_admission_reclaimer;

const MANAGED_PROCESS_LOG_TARGET: &str = module_path!();

/// Upper bound for synchronous Windows process operations moved off Tokio's
/// async worker threads.
#[cfg(windows)]
pub const WINDOWS_PROCESS_OPERATION_TIMEOUT: Duration = Duration::from_secs(30);

/// Creation flag used when Job membership must be established before any
/// child code is allowed to run.
#[cfg(windows)]
pub const WINDOWS_CREATE_SUSPENDED: u32 = winapi::um::winbase::CREATE_SUSPENDED;

/// Admission and containment owner for one managed root process tree.
///
/// Keep this value alive until the root has been reaped. On Windows its Job
/// Object also owns every descendant in the tree.
pub struct ManagedRootProcess {
    admission: AdmissionReservation,
    #[cfg(windows)]
    job: Arc<crate::win::JobObject>,
}

impl ManagedRootProcess {
    /// Open a normally running Windows root by PID and attach it to the Job.
    #[cfg(windows)]
    pub fn attach(&self, pid: u32) -> io::Result<()> {
        self.attach_with_access(pid, 0).map(drop)
    }

    #[cfg(windows)]
    fn attach_with_access(
        &self,
        pid: u32,
        extra_access: u32,
    ) -> io::Result<std::os::windows::io::OwnedHandle> {
        use std::os::windows::io::FromRawHandle;
        use std::os::windows::io::OwnedHandle;
        use winapi::um::processthreadsapi::OpenProcess;
        use winapi::um::winnt::PROCESS_SET_QUOTA;
        use winapi::um::winnt::PROCESS_TERMINATE;

        self.admission.observe(RootCustody::Attaching, "attach_started");
        // SAFETY: OpenProcess takes only scalar arguments; a successful non-null result is a
        // new owned process handle.
        let access = PROCESS_SET_QUOTA | PROCESS_TERMINATE;
        let mut raw = unsafe { OpenProcess(access | extra_access, 0, pid) };
        if raw.is_null() && extra_access != 0 {
            // Extra resume rights are optional: retain the original thread-scan path
            // on systems where only the Job assignment rights are available.
            // SAFETY: As above, this opens a new owned handle using scalar arguments.
            raw = unsafe { OpenProcess(access, 0, pid) };
        }
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: The null failure result was rejected, and this is the sole owner of the
        // handle returned by OpenProcess.
        let process = unsafe { OwnedHandle::from_raw_handle(raw.cast()) };
        self.job.assign_process(raw.cast())?;
        self.admission.observe(RootCustody::Contained, "contained");
        Ok(process)
    }

    /// Attach a `CREATE_SUSPENDED` child to the Job and then resume all of its
    /// threads. Prefer resuming through the process handle; fall back to thread
    /// enumeration when the optional native API is unavailable or fails.
    #[cfg(windows)]
    pub fn attach_and_resume(&self, pid: u32) -> io::Result<()> {
        self.attach_and_resume_checked(pid, || Ok(()))
    }

    #[cfg(windows)]
    pub(crate) fn attach_and_resume_checked(
        &self,
        pid: u32,
        before_resume: impl Fn() -> io::Result<()>,
    ) -> io::Result<()> {
        use std::os::windows::io::AsHandle;
        use winapi::um::winnt::PROCESS_SUSPEND_RESUME;

        let process = self.attach_with_access(pid, PROCESS_SUSPEND_RESUME)?;
        resume_process(process.as_handle(), pid, nt_resume_process(), before_resume)
    }

    /// Prevent descendant launchers from escaping this root's Windows job.
    /// Configure this before attaching and resuming the root.
    #[cfg(windows)]
    pub fn require_descendant_containment(&self) -> io::Result<()> {
        self.job.require_descendant_containment()
    }

    /// Bind the observation only after successful attachment of a suspended root.
    #[cfg(windows)]
    pub fn bind_contained_root(&self, root: &crate::process_observation::ObservedProcess) {
        self.job.bind_contained_root(root);
    }

    #[cfg(windows)]
    pub fn terminate(&self) -> io::Result<()> {
        self.job.terminate()
    }

    /// Request tree termination and check native accounting once. An
    /// incomplete job remains owned for a later reconciliation step.
    #[cfg(windows)]
    pub(crate) fn try_terminate(&self) -> io::Result<bool> {
        self.job.try_terminate()
    }

    #[cfg(windows)]
    pub(crate) fn tree_is_empty(&self) -> io::Result<bool> {
        self.job.active_process_count().map(|count| count == 0)
    }

    #[cfg(windows)]
    pub(crate) fn replay_job(&self) -> Arc<crate::JobObject> {
        let job = Arc::clone(&self.job);
        self.admission.observe(RootCustody::ReplayControlCloned, "replay_control_cloned");
        job
    }

    #[cfg(windows)]
    pub(crate) fn conpty_job(&self) -> Arc<crate::JobObject> {
        Arc::clone(&self.job)
    }

    #[cfg(windows)]
    pub(crate) fn mark_conpty_contained(&self) {
        self.admission.observe(RootCustody::Contained, "contained");
    }

    #[cfg(windows)]
    pub(crate) fn reconcile_unstarted_conpty(self: &Arc<Self>, mut child: crate::win::WinChild) {
        use portable_pty::Child;
        use winapi::um::processthreadsapi::TerminateProcess;

        self.admission.observe(RootCustody::CleanupWait, "cleanup_wait");
        let owner = Arc::clone(self);
        let mut root_reaped = false;
        let mut job_empty = false;
        crate::process::retain_process_reconciliation(
            "codex-failed-conpty-spawn-cleanup",
            move || {
                if !job_empty {
                    match owner.try_terminate() {
                        Ok(empty) => job_empty = empty,
                        Err(_) if !root_reaped => {
                            if let Some(process) = child.as_raw_handle() {
                                // SAFETY: the retained WinChild owns this process handle.
                                unsafe { TerminateProcess(process.cast(), 1) };
                            }
                        }
                        Err(_) => {}
                    }
                }
                if !root_reaped && let Some(_status) = child.try_wait()? {
                    root_reaped = true;
                    owner.admission.observe(RootCustody::RootExited, "root_exited");
                }
                if root_reaped && job_empty {
                    Ok(())
                } else {
                    Err(io::Error::from(io::ErrorKind::WouldBlock))
                }
            },
            |error| log::error!("could not start suspended ConPTY cleanup; native custody retained: {error}"),
        );
    }

    /// Terminate and reap a child whose containment setup failed.
    ///
    /// The caller waits at most five seconds. The cleanup task continues owning
    /// the child and admission slot until the native wait completes, including
    /// when the caller is cancelled or both termination operations fail.
    #[cfg(windows)]
    pub fn cleanup_after_failed_attach(
        self,
        child: tokio::process::Child,
    ) -> impl Future<Output = io::Result<()>> {
        self.cleanup_child(child, /*always_terminate_root*/ true, None, None)
    }

    /// Like failed-attachment cleanup, with a root exit observer owned by the
    /// cleanup task. The observer runs only on a native exit status, even if
    /// the caller timed out or tree termination failed.
    #[cfg(windows)]
    pub fn cleanup_after_failed_attach_with_exit_observer(
        self,
        child: tokio::process::Child,
        on_root_exit: impl FnOnce(std::process::ExitStatus) + Send + 'static,
    ) -> impl Future<Output = io::Result<()>> {
        self.cleanup_child(
            child,
            /*always_terminate_root*/ true,
            None,
            Some(Box::new(on_root_exit)),
        )
    }

    /// Terminate a contained process tree and retain its admission until reaped.
    /// The caller has the same five-second limit as failed-attachment cleanup.
    #[cfg(windows)]
    pub fn terminate_and_reap(
        self,
        child: tokio::process::Child,
    ) -> impl Future<Output = io::Result<()>> {
        self.cleanup_child(child, /*always_terminate_root*/ false, None, None)
    }

    /// Observe the root being reaped independently of descendant cleanup.
    #[cfg(windows)]
    pub fn terminate_and_reap_with_exit_observer(
        self,
        child: tokio::process::Child,
        on_root_exit: impl FnOnce(std::process::ExitStatus) + Send + 'static,
    ) -> impl Future<Output = io::Result<()>> {
        self.cleanup_child(
            child,
            /*always_terminate_root*/ false,
            None,
            Some(Box::new(on_root_exit)),
        )
    }

    /// Transfer an observed child to retained cleanup. Pass `attached = true`
    /// only after successful Job attachment. The five-second caller result is
    /// separate from the root-only observation written when the child is reaped.
    #[cfg(windows)]
    pub fn cleanup_observed_child(
        self,
        child: tokio::process::Child,
        observation: crate::process_observation::ObservedProcess,
        attached: bool,
    ) -> impl Future<Output = io::Result<()>> {
        self.cleanup_child(child, !attached, Some(observation), None)
    }

    #[cfg(windows)]
    fn cleanup_child(
        self,
        mut child: tokio::process::Child,
        always_terminate_root: bool,
        observation: Option<crate::process_observation::ObservedProcess>,
        on_root_exit: Option<Box<dyn FnOnce(std::process::ExitStatus) + Send>>,
    ) -> impl Future<Output = io::Result<()>> {
        self.admission.observe(RootCustody::CleanupWait, "cleanup_wait");
        let (finished, completion) = tokio::sync::oneshot::channel();
        let mut finished = Some(finished);
        let mut owner = Some(self);
        let (mut on_root_exit, observer_completion) = match on_root_exit {
            Some(observer) => {
                let (finished, completion) = tokio::sync::oneshot::channel();
                (Some((observer, finished)), Some(completion))
            }
            None => (None, None),
        };
        let mut root_reaped = false;
        let mut tree_empty = false;
        let mut warned_job = false;
        let mut warned_root = false;
        let mut warned_wait = false;

        // Register before returning the future. Dropping the unpolled observer
        // does not lose custody. The runtime-independent owner retries one
        // finite native cleanup step at a time.
        crate::process::retain_process_reconciliation(
            "codex-failed-spawn-cleanup",
            move || {
                let Some(managed) = &owner else {
                    return Ok(());
                };
                let mut job_request_failed = false;
                if !tree_empty {
                    match managed.try_terminate() {
                        Ok(empty) => tree_empty = empty,
                        Err(error) => {
                            job_request_failed = true;
                            if !warned_job {
                                log::warn!("failed to terminate managed process Job; retrying: {error}");
                                warned_job = true;
                            }
                        }
                    }
                }
                if !root_reaped {
                    // A failed attachment can leave the root outside the Job.
                    if (always_terminate_root || job_request_failed)
                        && let Err(error) = child.start_kill()
                        && !warned_root
                    {
                        log::warn!("failed to terminate managed root process; retrying: {error}");
                        warned_root = true;
                    }
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            root_reaped = true;
                            managed.admission.observe(RootCustody::RootExited, "root_exited");
                            if let Some(observation) = &observation {
                                observation.cleanup_observed("root_reaped; descendants_unknown");
                            }
                            if let Some((observer, finished)) = on_root_exit.take() {
                                // An arbitrary observer must not hold admission
                                // or block the shared native cleanup queue.
                                let mut notification = Some((observer, finished, status));
                                crate::process::retain_blocking_process_reconciliation(
                                    "codex-managed-root-exit-observer",
                                    move || {
                                        if let Some((observer, finished, status)) = notification.take() {
                                            observer(status);
                                            let _ = finished.send(());
                                        }
                                        Ok(())
                                    },
                                    |error| log::error!("could not start root exit observer worker; callback retained: {error}"),
                                );
                            }
                        }
                        Ok(None) => {}
                        Err(error) if !warned_wait => {
                            log::warn!("failed to observe managed root exit; retrying: {error}");
                            warned_wait = true;
                        }
                        Err(_) => {}
                    }
                }
                if root_reaped && tree_empty {
                    drop(owner.take());
                    if let Some(finished) = finished.take() {
                        let _ = finished.send(());
                    }
                    Ok(())
                } else {
                    managed.admission.observe(RootCustody::CleanupReconciliation, "cleanup_reconciliation");
                    Err(io::Error::from(io::ErrorKind::WouldBlock))
                }
            },
            |error| log::error!("could not start failed-spawn cleanup; native custody retained: {error}"),
        );
        async move {
            let deadline = Instant::now() + Duration::from_secs(5);
            tokio::time::timeout_at(deadline, completion)
                .await
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        "managed process cleanup did not finish within five seconds; its owner is still reconciling native shutdown",
                    )
                })?
                .map_err(|error| io::Error::other(format!("managed process cleanup owner failed: {error}")))?;
            if let Some(observer_completion) = observer_completion {
                // Preserve callback-before-success for callers that observe
                // exit, without gating native cleanup or admission release.
                // An observer panic is not a native shutdown failure.
                let _ = tokio::time::timeout_at(deadline, observer_completion)
                    .await
                    .map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::TimedOut,
                            "managed process root exit observer did not finish within five seconds; native shutdown was confirmed",
                        )
                    })?;
            }
            Ok(())
        }
    }

    #[cfg(windows)]
    pub fn preserve_descendants(&self) -> io::Result<()> {
        // Callers take this path only after obtaining the root's exit status.
        self.admission.observe(RootCustody::RootExited, "root_exited");
        self.job.preserve_descendants_or_reconcile()
    }
}

#[cfg(windows)]
impl crate::process::ChildTerminator for ManagedRootProcess {
    fn signal(&mut self, signal: crate::process::ProcessSignal) -> io::Result<()> {
        Err(crate::process::unsupported_signal(signal))
    }

    fn kill(&mut self) -> io::Result<()> {
        self.terminate()
    }

    fn tree_is_empty(&self) -> io::Result<bool> {
        ManagedRootProcess::tree_is_empty(self)
    }
}

/// A blocking native operation checks this immediately before each commit point.
/// Once a native call has started, its worker still owns the result and cleanup.
#[cfg(windows)]
pub(crate) struct WindowsOperation {
    deadline: Instant,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(windows)]
impl WindowsOperation {
    pub(crate) fn check(&self) -> io::Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Windows process operation cancelled",
            ));
        }
        if Instant::now() >= self.deadline {
            return Err(windows_operation_timeout());
        }
        Ok(())
    }
}

#[cfg(windows)]
fn windows_operation_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "Windows process operation deadline expired",
    )
}

/// Run a synchronous Windows process operation on Tokio's blocking pool with
/// a bounded wait so a stuck loader cannot stall an async worker thread.
#[cfg(windows)]
pub async fn run_windows_process_operation<T, F>(timeout: Duration, operation: F) -> io::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> io::Result<T> + Send + 'static,
{
    run_windows_process_operation_before(Instant::now() + timeout, move |_| operation()).await
}

#[cfg(windows)]
pub(crate) async fn run_windows_process_operation_before<T, E, F>(
    deadline: Instant,
    operation: F,
) -> Result<T, E>
where
    T: Send + 'static,
    E: From<io::Error> + Send + 'static,
    F: FnOnce(&WindowsOperation) -> Result<T, E> + Send + 'static,
{
    struct CancelOnDrop {
        cancelled: Arc<std::sync::atomic::AtomicBool>,
        abort: tokio::task::AbortHandle,
    }

    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.cancelled.store(true, Ordering::Release);
            self.abort.abort();
        }
    }

    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let control = WindowsOperation {
        deadline,
        cancelled: Arc::clone(&cancelled),
    };
    control.check()?;
    let observation = crate::process_observation::ProcessObservationContext::current();
    let task = tokio::task::spawn_blocking(move || {
        crate::process_observation::ProcessObservationContext::scope_sync(observation, || {
            control.check()?;
            operation(&control)
        })
    });
    let _cancel = CancelOnDrop {
        cancelled,
        abort: task.abort_handle(),
    };
    tokio::time::timeout_at(deadline, task)
        .await
        .map_err(|_| windows_operation_timeout())?
        .map_err(|error| io::Error::other(format!("Windows process task failed: {error}")))?
}

#[cfg(windows)]
type NtResumeProcess =
    unsafe extern "system" fn(winapi::um::winnt::HANDLE) -> winapi::shared::ntdef::NTSTATUS;

#[cfg(windows)]
fn nt_resume_process() -> Option<NtResumeProcess> {
    use winapi::shared::minwindef::FARPROC;
    use winapi::um::libloaderapi::GetModuleHandleW;
    use winapi::um::libloaderapi::GetProcAddress;

    static RESUME: OnceLock<Option<NtResumeProcess>> = OnceLock::new();
    *RESUME.get_or_init(|| {
        let module_name = "ntdll.dll\0".encode_utf16().collect::<Vec<_>>();
        // SAFETY: module_name is NUL-terminated. ntdll is a process-lifetime system
        // module; this borrowed module handle must not be passed to FreeLibrary.
        let module = unsafe { GetModuleHandleW(module_name.as_ptr()) };
        if module.is_null() {
            return None;
        }
        // SAFETY: module is live and the export name is NUL-terminated.
        let address = unsafe { GetProcAddress(module, c"NtResumeProcess".as_ptr()) };
        if address.is_null() {
            return None;
        }
        // SAFETY: NtResumeProcess takes a process HANDLE and returns NTSTATUS using
        // the Windows system ABI. ntdll remains loaded for the cached pointer's lifetime.
        Some(unsafe { std::mem::transmute::<FARPROC, NtResumeProcess>(address) })
    })
}

#[cfg(windows)]
fn resume_process(
    process: std::os::windows::io::BorrowedHandle<'_>,
    pid: u32,
    native_resume: Option<NtResumeProcess>,
    before_resume: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;

    if let Some(native_resume) = native_resume {
        before_resume()?;
        // SAFETY: The borrowed process handle remains live for this call. Windows
        // checks its access rights; NTSTATUS is successful when nonnegative.
        if unsafe { native_resume(process.as_raw_handle().cast()) } >= 0 {
            return Ok(());
        }
    }
    // NtResumeProcess is undocumented: preserve the supported thread APIs as a
    // compatibility path rather than making successful process creation depend on it.
    resume_process_threads(pid, before_resume)
}

#[cfg(windows)]
fn resume_process_threads(pid: u32, before_resume: impl Fn() -> io::Result<()>) -> io::Result<()> {
    use std::mem::size_of;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::io::FromRawHandle;
    use std::os::windows::io::OwnedHandle;
    use winapi::shared::minwindef::FALSE;
    use winapi::um::handleapi::INVALID_HANDLE_VALUE;
    use winapi::um::processthreadsapi::OpenThread;
    use winapi::um::processthreadsapi::ResumeThread;
    use winapi::um::tlhelp32::CreateToolhelp32Snapshot;
    use winapi::um::tlhelp32::TH32CS_SNAPTHREAD;
    use winapi::um::tlhelp32::THREADENTRY32;
    use winapi::um::tlhelp32::Thread32First;
    use winapi::um::tlhelp32::Thread32Next;
    use winapi::um::winnt::THREAD_SUSPEND_RESUME;

    // SAFETY: The snapshot flags and PID are scalar values; failure is checked before the
    // returned handle is used.
    let raw_snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if raw_snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateToolhelp32Snapshot succeeded and transfers one handle, which this
    // OwnedHandle closes exactly once.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw_snapshot.cast()) };
    // SAFETY: THREADENTRY32 contains only integer fields; zero is a valid value for every field
    // before dwSize is set.
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<THREADENTRY32>() as u32;
    // SAFETY: snapshot owns a live snapshot handle; entry is writable and its dwSize describes
    // the complete THREADENTRY32.
    let mut has_entry = unsafe { Thread32First(snapshot.as_raw_handle().cast(), &mut entry) } != 0;
    let mut resumed = 0usize;

    while has_entry {
        if entry.th32OwnerProcessID == pid {
            let raw_thread =
                // SAFETY: The requested access and thread ID are scalar arguments; the returned
                // handle is checked for failure.
                unsafe { OpenThread(THREAD_SUSPEND_RESUME, FALSE, entry.th32ThreadID) };
            if raw_thread.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: OpenThread returned a non-null owned handle that has no other owning
            // wrapper.
            let thread = unsafe { OwnedHandle::from_raw_handle(raw_thread.cast()) };
            before_resume()?;
            // SAFETY: thread owns the live handle opened with THREAD_SUSPEND_RESUME access for
            // this call.
            if unsafe { ResumeThread(thread.as_raw_handle().cast()) } == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            resumed += 1;
        }
        // SAFETY: snapshot and the writable, size-initialized entry remain alive throughout
        // enumeration.
        has_entry = unsafe { Thread32Next(snapshot.as_raw_handle().cast(), &mut entry) } != 0;
    }

    if resumed == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no thread found for suspended process {pid}"),
        ));
    }
    Ok(())
}


