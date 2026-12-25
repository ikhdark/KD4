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

use super::ManagedRootProcess;
#[cfg(windows)]
use super::WINDOWS_PROCESS_OPERATION_TIMEOUT;
#[cfg(windows)]
use super::run_windows_process_operation_before;

const MANAGED_ROOT_WARNING_THRESHOLD: usize = 384;
const MANAGED_ROOT_LIMIT: usize = 1024;
const MANAGED_ROOT_RECLAIM_TIMEOUT: Duration = Duration::from_secs(5);
const ADMISSION_OBSERVATION_TARGET: &str = "codex_managed_root_admission";
const ADMISSION_EVENT_LIMIT: usize = 256;
const ADMISSION_CENSUS_LIMIT: usize = 4;

static MANAGED_ROOT_COUNT: AtomicUsize = AtomicUsize::new(0);
static MANAGED_ROOT_RELEASED: tokio::sync::Notify = tokio::sync::Notify::const_new();
static NEXT_MANAGED_ROOT_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_RECLAIMER_ID: AtomicU64 = AtomicU64::new(1);
static ADMISSION_RECLAIMERS: OnceLock<Mutex<Vec<(u64, AdmissionReclaimer)>>> = OnceLock::new();
static ADMISSION_RECLAIM_PERMIT: OnceLock<tokio::sync::Semaphore> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum RootCustody {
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

enum AdmissionEvent {
    Custody(RootCustody),
    AtLimit,
    Released,
    ReclaimStarted,
    ReclaimAdmitted,
    ReclaimRejected,
    ReclaimFailed,
    ReclaimTimedOut,
}

impl AdmissionEvent {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Custody(RootCustody::Preparing) => "reserved",
            Self::Custody(RootCustody::Reserved) => "ready",
            #[cfg(windows)]
            Self::Custody(RootCustody::Attaching) => "attach_started",
            #[cfg(windows)]
            Self::Custody(RootCustody::Contained) => "contained",
            #[cfg(windows)]
            Self::Custody(RootCustody::RootExited) => "root_exited",
            #[cfg(windows)]
            Self::Custody(RootCustody::ReplayControlCloned) => "replay_control_cloned",
            #[cfg(windows)]
            Self::Custody(RootCustody::CleanupWait) => "cleanup_wait",
            #[cfg(windows)]
            Self::Custody(RootCustody::CleanupReconciliation) => "cleanup_reconciliation",
            Self::AtLimit => "at_limit",
            Self::Released => "released",
            Self::ReclaimStarted => "reclaim_started",
            Self::ReclaimAdmitted => "reclaim_admitted",
            Self::ReclaimRejected => "reclaim_rejected",
            Self::ReclaimFailed => "reclaim_failed",
            Self::ReclaimTimedOut => "reclaim_timed_out",
        }
    }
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
    event: AdmissionEvent,
    lifecycle_id: Option<u64>,
    reclaim_id: Option<u64>,
    count: usize,
    census: Option<Vec<(u64, RootCustody)>>,
    emit_event: bool,
}

impl AdmissionObserver {
    fn record(
        &mut self,
        event: AdmissionEvent,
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
                self.event.as_str(),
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
pub(super) struct AdmissionReservation {
    id: u64,
    charged: bool,
}

impl AdmissionReservation {
    /// An identity without a charge, for a root outside the process-wide limit.
    fn uncharged() -> Self {
        Self { id: NEXT_MANAGED_ROOT_ID.fetch_add(1, Ordering::Relaxed), charged: false }
    }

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
                    observer.record(AdmissionEvent::AtLimit, None, reclaim_id, census)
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
            let stage = RootCustody::Preparing;
            observer.roots.insert(id, stage);
            let census = count >= observer.sample_at && observer.samples < ADMISSION_CENSUS_LIMIT;
            if census {
                observer.samples += 1;
            }
            observer.record(AdmissionEvent::Custody(stage), Some(id), reclaim_id, census)
        });
        drop(observer);
        if let Some(observation) = observation {
            observation.emit();
        }
        if count == MANAGED_ROOT_WARNING_THRESHOLD {
            log::warn!(
                target: super::MANAGED_PROCESS_LOG_TARGET,
                "managed root process count reached warning threshold ({count}/{MANAGED_ROOT_LIMIT})"
            );
        }
        Ok(Self { id, charged: true })
    }

    pub(super) fn observe(&self, stage: RootCustody) {
        if !self.charged {
            return;
        }
        if let Some(observer) = admission_observer() {
            let mut observer = observer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if observer.roots.insert(self.id, stage) != Some(stage) {
                let observation =
                    observer.record(AdmissionEvent::Custody(stage), Some(self.id), None, false);
                drop(observer);
                observation.emit();
            }
        }
    }
}

impl Drop for AdmissionReservation {
    fn drop(&mut self) {
        if !self.charged {
            return;
        }
        let mut observer = admission_observer()
            .map(|observer| observer.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        let remaining = MANAGED_ROOT_COUNT.fetch_sub(1, Ordering::AcqRel) - 1;
        let observation = observer.as_mut().map(|observer| {
            observer.roots.remove(&self.id);
            observer.record(AdmissionEvent::Released, Some(self.id), None, false)
        });
        drop(observer);
        if remaining == MANAGED_ROOT_LIMIT - 1 {
            MANAGED_ROOT_RELEASED.notify_waiters();
        }
        if let Some(observation) = observation {
            observation.emit();
        }
        log::debug!(
            target: super::MANAGED_PROCESS_LOG_TARGET,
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
        Err(error) if ManagedRootProcess::is_capacity_refusal(&error) => Ok(None),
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

    /// Contain a short probe that must also run while every slot is taken.
    #[cfg(windows)]
    pub(crate) fn contain_uncharged() -> io::Result<Self> {
        Ok(Self {
            admission: AdmissionReservation::uncharged(),
            job: Arc::new(crate::win::JobObject::create_contained()?),
        })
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

        admission.observe(RootCustody::Reserved);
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
        observe_reclaim(AdmissionEvent::ReclaimStarted);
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
            Ok(Ok(_)) => AdmissionEvent::ReclaimAdmitted,
            Ok(Err(error)) if Self::is_capacity_refusal(error) => AdmissionEvent::ReclaimRejected,
            Ok(Err(_)) => AdmissionEvent::ReclaimFailed,
            Err(_) => AdmissionEvent::ReclaimTimedOut,
        });
        result?
    }

    pub fn id(&self) -> u64 {
        self.admission.id
    }
}
