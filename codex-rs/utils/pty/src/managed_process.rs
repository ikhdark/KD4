use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::time::Instant;

const MANAGED_ROOT_WARNING_THRESHOLD: usize = 384;
const MANAGED_ROOT_LIMIT: usize = 1024;
const MANAGED_ROOT_RECLAIM_TIMEOUT: Duration = Duration::from_secs(5);
const ADMISSION_OBSERVATION_TARGET: &str = "codex_managed_root_admission";
const ADMISSION_EVENT_LIMIT: usize = 256;
const ADMISSION_CENSUS_LIMIT: usize = 4;

/// Upper bound for synchronous Windows process operations moved off Tokio's
/// async worker threads.
#[cfg(windows)]
pub const WINDOWS_PROCESS_OPERATION_TIMEOUT: Duration = Duration::from_secs(30);

/// Creation flag used when Job membership must be established before any
/// child code is allowed to run.
#[cfg(windows)]
pub const WINDOWS_CREATE_SUSPENDED: u32 = winapi::um::winbase::CREATE_SUSPENDED;

static MANAGED_ROOT_COUNT: AtomicUsize = AtomicUsize::new(0);
static MANAGED_ROOT_RELEASED: tokio::sync::Notify = tokio::sync::Notify::const_new();
static NEXT_MANAGED_ROOT_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_RECLAIMER_ID: AtomicU64 = AtomicU64::new(1);
static ADMISSION_RECLAIMERS: OnceLock<Mutex<Vec<(u64, AdmissionReclaimer)>>> = OnceLock::new();
static ADMISSION_RECLAIM_PERMIT: OnceLock<tokio::sync::Semaphore> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq)]
enum RootCustody {
    Preparing,
    Reserved,
    #[cfg(windows)]
    Attaching,
    #[cfg(windows)]
    Contained,
    #[cfg(windows)]
    RootExited,
    #[cfg(windows)]
    ReplayControlCloned,
    #[cfg(windows)]
    CleanupWait,
    #[cfg(windows)]
    CleanupReconciliation,
}

struct AdmissionObserver {
    sample_at: usize,
    roots: BTreeMap<u64, RootCustody>,
    sequence: usize,
    samples: usize,
    rejections: usize,
}

fn admission_observer() -> Option<&'static Mutex<AdmissionObserver>> {
    static OBSERVER: OnceLock<Option<Mutex<AdmissionObserver>>> = OnceLock::new();
    OBSERVER
        .get_or_init(|| {
            // Only changes the diagnostic sampling threshold, never admission.
            let sample_at = std::env::var("CODEX_MANAGED_ROOT_OBSERVE_AT")
                .ok()?
                .parse()
                .ok()?;
            (1..=MANAGED_ROOT_LIMIT).contains(&sample_at).then(|| {
                Mutex::new(AdmissionObserver {
                    sample_at,
                    roots: BTreeMap::new(),
                    sequence: 0,
                    samples: 0,
                    rejections: 0,
                })
            })
        })
        .as_ref()
}

struct AdmissionObservation {
    sequence: usize,
    event: &'static str,
    lifecycle_id: Option<u64>,
    reclaim_id: Option<u64>,
    count: usize,
    census: Option<Vec<(u64, RootCustody)>>,
    emit_event: bool,
}

impl AdmissionObserver {
    fn record(
        &mut self,
        event: &'static str,
        lifecycle_id: Option<u64>,
        reclaim_id: Option<u64>,
        census: bool,
    ) -> AdmissionObservation {
        self.sequence = self.sequence.saturating_add(1);
        AdmissionObservation {
            sequence: self.sequence,
            event,
            lifecycle_id,
            reclaim_id,
            count: MANAGED_ROOT_COUNT.load(Ordering::Acquire),
            census: census.then(|| self.roots.iter().map(|(&id, &state)| (id, state)).collect()),
            emit_event: self.sequence <= ADMISSION_EVENT_LIMIT,
        }
    }
}

impl AdmissionObservation {
    fn emit(self) {
        // Never format or dispatch a log while holding the census lock.
        if self.emit_event || self.census.is_some() {
            log::debug!(
                target: ADMISSION_OBSERVATION_TARGET,
                "managed_root_admission seq={} event={} lifecycle_id={:?} reclaim_id={:?} count={} limit={MANAGED_ROOT_LIMIT} census={:?}",
                self.sequence,
                self.event,
                self.lifecycle_id,
                self.reclaim_id,
                self.count,
                self.census,
            );
        }
    }
}

fn check_reservation_deadline(deadline: Option<Instant>) -> io::Result<()> {
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "managed root reservation deadline expired",
        ));
    }
    Ok(())
}

/// A charge starts before native containment setup, and unwinds with the same
/// identity on both setup failure and normal/cancelled cleanup.
struct AdmissionReservation {
    id: u64,
}

impl AdmissionReservation {
    fn acquire(reclaim_id: Option<u64>, deadline: Option<Instant>) -> io::Result<Self> {
        // When observing, serialize the count mutation and census bookkeeping
        // together. The unobserved hot path keeps the existing atomic gate.
        let mut observer = admission_observer()
            .map(|observer| observer.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        let mut current = MANAGED_ROOT_COUNT.load(Ordering::Acquire);
        loop {
            // Check after taking the observer lock and again on each failed CAS.
            // Dropping the async waiter does not cancel a queued Windows worker.
            check_reservation_deadline(deadline)?;
            if current >= MANAGED_ROOT_LIMIT {
                let observation = observer.as_mut().map(|observer| {
                    let census = observer.rejections < ADMISSION_CENSUS_LIMIT;
                    if census {
                        observer.rejections += 1;
                    }
                    observer.record("at_limit", None, reclaim_id, census)
                });
                drop(observer);
                if let Some(observation) = observation {
                    observation.emit();
                }
                return Err(io::Error::other(AdmissionCapacityExhausted));
            }
            match MANAGED_ROOT_COUNT.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }

        let id = NEXT_MANAGED_ROOT_ID.fetch_add(1, Ordering::Relaxed);
        let count = current + 1;
        let observation = observer.as_mut().map(|observer| {
            observer.roots.insert(id, RootCustody::Preparing);
            let census = count >= observer.sample_at && observer.samples < ADMISSION_CENSUS_LIMIT;
            if census {
                observer.samples += 1;
            }
            observer.record("reserved", Some(id), reclaim_id, census)
        });
        drop(observer);
        if let Some(observation) = observation {
            observation.emit();
        }
        if count == MANAGED_ROOT_WARNING_THRESHOLD {
            log::warn!(
                "managed root process count reached warning threshold ({count}/{MANAGED_ROOT_LIMIT})"
            );
        }
        Ok(Self { id })
    }

    fn observe(&self, stage: RootCustody, event: &'static str) {
        if let Some(observer) = admission_observer() {
            let mut observer = observer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if observer.roots.insert(self.id, stage) != Some(stage) {
                let observation = observer.record(event, Some(self.id), None, false);
                drop(observer);
                observation.emit();
            }
        }
    }
}

impl Drop for AdmissionReservation {
    fn drop(&mut self) {
        let mut observer = admission_observer()
            .map(|observer| observer.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        let remaining = MANAGED_ROOT_COUNT.fetch_sub(1, Ordering::AcqRel) - 1;
        let observation = observer.as_mut().map(|observer| {
            observer.roots.remove(&self.id);
            observer.record("released", Some(self.id), None, false)
        });
        drop(observer);
        if remaining == MANAGED_ROOT_LIMIT - 1 {
            MANAGED_ROOT_RELEASED.notify_waiters();
        }
        if let Some(observation) = observation {
            observation.emit();
        }
        log::debug!(
            "released managed root process lifecycle_id={} remaining={remaining}",
            self.id
        );
    }
}

pub type ManagedRootReclaimFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
pub type ManagedRootReclaimHook = Arc<dyn Fn() -> ManagedRootReclaimFuture + Send + Sync>;

#[derive(Clone)]
struct AdmissionReclaimer {
    retire_zero_lease_mcp_generations: ManagedRootReclaimHook,
    evict_one_eligible_task: ManagedRootReclaimHook,
}

pub struct ManagedRootAdmissionReclaimerGuard {
    id: u64,
}

impl Drop for ManagedRootAdmissionReclaimerGuard {
    fn drop(&mut self) {
        admission_reclaimers()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(id, _)| *id != self.id);
    }
}

/// Reclaim hooks can be dropped when a native slot opens or the reclaim deadline
/// expires. Any retirement or eviction already handed off must have its own owner.
pub fn install_managed_root_admission_reclaimer(
    retire_zero_lease_mcp_generations: ManagedRootReclaimHook,
    evict_one_eligible_task: ManagedRootReclaimHook,
) -> ManagedRootAdmissionReclaimerGuard {
    let id = NEXT_RECLAIMER_ID.fetch_add(1, Ordering::Relaxed);
    admission_reclaimers()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((
            id,
            AdmissionReclaimer {
                retire_zero_lease_mcp_generations,
                evict_one_eligible_task,
            },
        ));
    ManagedRootAdmissionReclaimerGuard { id }
}

fn admission_reclaimers() -> &'static Mutex<Vec<(u64, AdmissionReclaimer)>> {
    ADMISSION_RECLAIMERS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Admission and containment owner for one managed root process tree.
///
/// Keep this value alive until the root has been reaped. On Windows its Job
/// Object also owns every descendant in the tree.
pub struct ManagedRootProcess {
    admission: AdmissionReservation,
    #[cfg(windows)]
    job: Arc<crate::win::JobObject>,
}

#[derive(Debug)]
struct AdmissionCapacityExhausted;

impl std::fmt::Display for AdmissionCapacityExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "managed root process limit reached ({MANAGED_ROOT_LIMIT})"
        )
    }
}

impl std::error::Error for AdmissionCapacityExhausted {}

fn reclaimable_reservation(
    result: io::Result<ManagedRootProcess>,
) -> io::Result<Option<ManagedRootProcess>> {
    match result {
        Ok(root) => Ok(Some(root)),
        Err(error)
            if error.get_ref().is_some_and(
                <dyn std::error::Error + Send + Sync>::is::<AdmissionCapacityExhausted>,
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

async fn wait_for_managed_root_capacity() {
    loop {
        let released = MANAGED_ROOT_RELEASED.notified();
        tokio::pin!(released);
        released.as_mut().enable();
        if MANAGED_ROOT_COUNT.load(Ordering::Acquire) < MANAGED_ROOT_LIMIT {
            return;
        }
        released.await;
    }
}

impl ManagedRootProcess {
    /// True only for the admission cap refusal before a new root is spawned.
    pub fn is_capacity_refusal(error: &io::Error) -> bool {
        error.get_ref().is_some_and(
            <dyn std::error::Error + Send + Sync>::is::<AdmissionCapacityExhausted>,
        )
    }

    /// Reserve one of the process-wide managed-root slots before spawning.
    pub fn reserve() -> io::Result<Self> {
        Self::reserve_inner(None, None)
    }

    fn reserve_inner(reclaim_id: Option<u64>, deadline: Option<Instant>) -> io::Result<Self> {
        Self::reserve_inner_checked(reclaim_id, deadline, || Ok(()))
    }

    fn reserve_inner_checked(
        reclaim_id: Option<u64>,
        deadline: Option<Instant>,
        before_native_setup: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<Self> {
        let admission = AdmissionReservation::acquire(reclaim_id, deadline)?;
        before_native_setup()?;
        #[cfg(windows)]
        let job = {
            // Admission observation can take time. Do not begin native setup if the
            // cutoff passed after the charge; the owned reservation unwinds it.
            check_reservation_deadline(deadline)?;
            let job = crate::win::JobObject::create()?;
            // Every managed launch promises cancellation of the contained
            // workload, including pipes and the direct core execution path.
            job.require_descendant_containment()?;
            job
        };

        admission.observe(RootCustody::Reserved, "ready");
        Ok(Self {
            admission,
            #[cfg(windows)]
            job: Arc::new(job),
        })
    }

    /// Reserve a root, attempting one deadline-bounded serialized cross-layer
    /// reclaim pass before rejecting a launch at the hard limit.
    pub async fn reserve_with_reclaim() -> io::Result<Self> {
        Self::reserve_with_reclaim_timeout(MANAGED_ROOT_RECLAIM_TIMEOUT, None).await
    }

    /// Apply the caller's absolute cutoff to every capacity attempt and to
    /// starting Job creation. The caller still bounds its own wait; native
    /// operations already started cannot be interrupted by this cutoff.
    #[cfg(windows)]
    pub async fn reserve_with_reclaim_before(deadline: Instant) -> io::Result<Self> {
        Self::reserve_with_reclaim_timeout(MANAGED_ROOT_RECLAIM_TIMEOUT, Some(deadline)).await
    }

    async fn reserve_on_worker(
        reclaim_id: Option<u64>,
        deadline: Option<Instant>,
    ) -> io::Result<Self> {
        #[cfg(windows)]
        {
            let operation_deadline = Instant::now() + WINDOWS_PROCESS_OPERATION_TIMEOUT;
            let operation_deadline = deadline.map_or(operation_deadline, |deadline| {
                deadline.min(operation_deadline)
            });
            run_windows_process_operation_before(operation_deadline, move |operation| {
                Self::reserve_inner_checked(reclaim_id, Some(operation_deadline), || operation.check())
            })
            .await
        }
        #[cfg(not(windows))]
        {
            Self::reserve_inner(reclaim_id, deadline)
        }
    }

    async fn reserve_with_reclaim_timeout(
        reclaim_timeout: Duration,
        deadline: Option<Instant>,
    ) -> io::Result<Self> {
        static NEXT_RECLAIM_REQUEST: AtomicU64 = AtomicU64::new(1);
        let reclaim_id = admission_observer()
            .map(|_| NEXT_RECLAIM_REQUEST.fetch_add(1, Ordering::Relaxed));
        if let Some(root) = reclaimable_reservation(Self::reserve_on_worker(reclaim_id, deadline).await)? {
            return Ok(root);
        }

        let observe_reclaim = |event| {
            if let Some(observer) = admission_observer() {
                let observation = observer
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .record(event, None, reclaim_id, false);
                observation.emit();
            }
        };
        check_reservation_deadline(deadline)?;
        observe_reclaim("reclaim_started");
        let reclaim_deadline = Instant::now() + reclaim_timeout;
        let reclaim_deadline = deadline.map_or(reclaim_deadline, |deadline| {
            deadline.min(reclaim_deadline)
        });
        let reserve = || Self::reserve_on_worker(reclaim_id, Some(reclaim_deadline));
        let reclaim = async {
            let permit = ADMISSION_RECLAIM_PERMIT
                .get_or_init(|| tokio::sync::Semaphore::new(1))
                .acquire();
            tokio::pin!(permit);
            let _reclaim = loop {
                tokio::select! {
                    biased;
                    result = &mut permit => {
                        break result.map_err(|error| {
                            io::Error::other(format!("admission reclaimer closed: {error}"))
                        })?;
                    }
                    () = wait_for_managed_root_capacity() => {
                        if let Some(root) = reclaimable_reservation(reserve().await)? {
                            return Ok(root);
                        }
                        tokio::task::yield_now().await;
                    }
                }
            };
            if let Some(root) = reclaimable_reservation(reserve().await)? {
                return Ok(root);
            }

            // Root finalizers release permits on drop. Drain already-ready drops
            // before asking the runtime and app-server owners to reclaim.
            tokio::task::yield_now().await;

            let reclaimers = admission_reclaimers()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .rev()
                .map(|(_, reclaimer)| reclaimer.clone())
                .collect::<Vec<_>>();
            if let Some(root) = reclaimable_reservation(reserve().await)? {
                return Ok(root);
            }
            for hook in reclaimers
                .iter()
                .map(|reclaimer| &reclaimer.retire_zero_lease_mcp_generations)
                .chain(reclaimers.iter().map(|reclaimer| &reclaimer.evict_one_eligible_task))
            {
                check_reservation_deadline(Some(reclaim_deadline))?;
                let work = hook();
                tokio::pin!(work);
                loop {
                    // Durable retirement can keep waiting after native cleanup.
                    // Keep polling the same hook if another launch takes the slot.
                    let finished = tokio::select! {
                        biased;
                        () = &mut work => true,
                        () = wait_for_managed_root_capacity() => false,
                    };
                    if let Some(root) = reclaimable_reservation(reserve().await)? {
                        return Ok(root);
                    }
                    if finished {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            }

            reserve().await
        };

        let timeout_error = || {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "managed root process reclamation timed out after {} ms at the hard limit ({MANAGED_ROOT_LIMIT})",
                    reclaim_timeout.as_millis()
                ),
            )
        };
        let result = match tokio::time::timeout_at(reclaim_deadline, reclaim).await {
            Ok(Err(error)) if error.kind() == io::ErrorKind::TimedOut
                && Instant::now() >= reclaim_deadline => Err(timeout_error()),
            Ok(result) => Ok(result),
            Err(_) => {
                // A simultaneous capacity release gets one last atomic attempt
                // only while the effective deadline can still authorize a Job.
                // Do not start worker/native work once the cutoff has passed.
                if Instant::now() < reclaim_deadline
                    && MANAGED_ROOT_COUNT.load(Ordering::Acquire) < MANAGED_ROOT_LIMIT
                {
                    match reclaimable_reservation(reserve().await) {
                        Ok(Some(root)) => Ok(Ok(root)),
                        Err(error) if error.kind() != io::ErrorKind::TimedOut => Ok(Err(error)),
                        _ => Err(timeout_error()),
                    }
                } else {
                    Err(timeout_error())
                }
            }
        };
        observe_reclaim(match &result {
            Ok(Ok(_)) => "reclaim_admitted",
            Ok(Err(error)) if error.get_ref().is_some_and(
                <dyn std::error::Error + Send + Sync>::is::<AdmissionCapacityExhausted>,
            ) => "reclaim_rejected",
            Ok(Err(_)) => "reclaim_failed",
            Err(_) => "reclaim_timed_out",
        });
        result?
    }

    pub fn id(&self) -> u64 {
        self.admission.id
    }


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


