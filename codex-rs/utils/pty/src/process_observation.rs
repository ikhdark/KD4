//! Root observations at successful creation boundaries, not a launcher.
//! Counts cover only instrumented roots; opaque descendants remain unknown.
use std::cell::RefCell;
use std::future::Future;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use serde::Serialize;

#[cfg(windows)]
mod cargo;

/// Diagnostic only. A claimed channel does not imply a complete trace.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CargoChannelStatus {
    Unavailable,
    Unclaimed,
    Claimed,
}

#[derive(Serialize)]
pub struct CargoObservation {
    pub version: u8,
    pub instance_id: String,
    pub execution_id: Option<String>,
    pub root_pid: Option<u32>,
    pub channel_status: CargoChannelStatus,
    pub writer_pid: Option<u64>,
    pub attempted: Option<u64>,
    pub rows: Vec<[u64; 7]>,
}

const DETAIL_LIMIT: usize = 256;
pub(crate) const UNIFIED_PIPE_PRODUCER: &str = "unified_pipe";
static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);
static RECORDER_ID: LazyLock<String> =
    LazyLock::new(|| format!("{}-{}", std::process::id(), unix_ms()));

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessRole {
    RequestedRoot,
    AuxiliaryRoot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DescendantCleanupObservation {
    ContainedWindowsJobEmpty,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessProvenance {
    BackendAcknowledgment,
    LocalOsCreation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProcessStart {
    /// Local image observation; absent for remote/opaque or inaccessible roots.
    pub resolved_executable: Option<String>,
    pub executable_identity: crate::environment_receipt::ExecutableIdentity,
    pub environment: Option<crate::environment_receipt::LaunchEnvironment>,
    pub instance_id: String,
    pub execution_id: Option<String>,
    pub producer: String,
    pub role: ProcessRole,
    pub os_pid: Option<u32>,
    /// An acknowledgment identifies a remote backend root, never a local OS PID.
    pub backend_identity: Option<String>,
    pub provenance: ProcessProvenance,
    pub observed_at_unix_ms: u64,
    pub cleanup_observation: Option<String>,
    /// Separate native containment evidence, not an inference from root exit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub descendant_cleanup_observation: Option<DescendantCleanupObservation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProcessStartSnapshot {
    pub schema_version: u16,
    /// Preserves requested provenance when an opaque backend has no native observer.
    pub unobserved_launch_environment: Option<crate::environment_receipt::LaunchEnvironment>,
    pub requested_root_starts_observed: u64,
    pub auxiliary_root_starts_observed: u64,
    pub dropped_details: u64,
    pub roots: Vec<ProcessStart>,
    pub shared_instance_references: Vec<ProcessStart>,
    /// None means unknown, not zero. No OS-wide census is performed.
    pub descendant_starts: Option<u64>,
    pub requested_root_coverage: String,
    pub auxiliary_root_coverage: String,
}

#[derive(Debug)]
struct RecordedRoot {
    #[cfg(windows)]
    cargo: Option<Option<cargo::Channel>>,
    creation: Arc<ProcessStart>,
    observation: Arc<ObservedProcessState>,
}

#[derive(Debug, Default, Clone, Copy)]
struct RootCleanup {
    outcome: Option<&'static str>,
    descendant: Option<DescendantCleanupObservation>,
}

#[derive(Debug, Default)]
struct ProcessStartDetails {
    roots: Vec<RecordedRoot>,
    shared_instance_references: Vec<Arc<ObservedProcessState>>,
}

#[derive(Debug, Default)]
pub struct ProcessStartRecorder {
    requested: AtomicU64,
    auxiliary: AtomicU64,
    dropped: AtomicU64,
    details: Mutex<ProcessStartDetails>,
}

impl ProcessStartRecorder {
    pub fn snapshot(&self) -> ProcessStartSnapshot {
        let details = self.details.try_lock().ok();
        let requested_root_starts_observed = self.requested.load(Ordering::Acquire);
        let auxiliary_root_starts_observed = self.auxiliary.load(Ordering::Acquire);
        let dropped_details = self.dropped.load(Ordering::Acquire) + u64::from(details.is_none());

        // Only clone pointers while holding the details lock. Reading cleanup
        // and materializing receipts run after releasing the guard writers
        // need to record births and references.
        let (roots, references) = details
            .map(|details| {
                let roots = details
                    .roots
                    .iter()
                    .map(|root| (Arc::clone(&root.creation), Arc::clone(&root.observation)))
                    .collect::<Vec<_>>();
                (roots, details.shared_instance_references.clone())
            })
            .unwrap_or_default();
        ProcessStartSnapshot {
            schema_version: 2,
            unobserved_launch_environment: None,
            requested_root_starts_observed,
            auxiliary_root_starts_observed,
            dropped_details,
            roots: roots
                .into_iter()
                .map(|(creation, observation)| {
                    let cleanup = *observation
                        .cleanup
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let mut start = (*creation).clone();
                    start.cleanup_observation = cleanup.outcome.map(str::to_owned);
                    start.descendant_cleanup_observation = cleanup.descendant;
                    start
                })
                .collect(),
            shared_instance_references: references
                .into_iter()
                .map(|observation| observation.creation.as_ref().clone())
                .collect(),
            descendant_starts: None,
            requested_root_coverage:
                "instrumented_boundaries_only; late creation may outlive this snapshot".into(),
            auxiliary_root_coverage:
                "instrumented_boundaries_only; uninstrumented producers unknown".into(),
        }
    }

    fn record_birth(&self, creation: Arc<ProcessStart>, observation: &Arc<ObservedProcessState>) {
        match creation.role {
            ProcessRole::RequestedRoot => &self.requested,
            ProcessRole::AuxiliaryRoot => &self.auxiliary,
        }
        .fetch_add(1, Ordering::Release);
        if let Ok(mut details) = self.details.try_lock()
            && details.roots.len() < DETAIL_LIMIT
        {
            #[cfg(windows)]
            let cargo = (creation.producer == UNIFIED_PIPE_PRODUCER
                && creation.role == ProcessRole::RequestedRoot
                && creation.resolved_executable.as_deref().and_then(|s| std::path::Path::new(s).file_name())
                    .is_some_and(|s| s.eq_ignore_ascii_case("cargo.exe") || s.eq_ignore_ascii_case("cargo-real.exe")))
                .then(|| creation.os_pid.and_then(cargo::Channel::create));
            details.roots.push(RecordedRoot {
                #[cfg(windows)]
                cargo,
                creation,
                observation: Arc::clone(observation),
            });
        } else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_reference(&self, observation: &Arc<ObservedProcessState>) {
        if let Ok(mut details) = self.details.try_lock() {
            let references = &mut details.shared_instance_references;
            if references
                .iter()
                .any(|reference| Arc::ptr_eq(reference, observation))
            {
                return;
            }
            if references.len() < DETAIL_LIMIT {
                references.push(Arc::clone(observation));
                return;
            }
        }
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone)]
pub struct ProcessObservationContext {
    recorder: Arc<ProcessStartRecorder>,
    execution_id: String,
    environment: Option<Arc<crate::environment_receipt::LaunchEnvironment>>,
}

tokio::task_local! { static ACTIVE: ProcessObservationContext; }
thread_local! { static BLOCKING: RefCell<Option<ProcessObservationContext>> = const { RefCell::new(None) }; }

impl ProcessObservationContext {
    pub fn new(recorder: Arc<ProcessStartRecorder>, execution_id: String) -> Self {
        Self {
            recorder,
            execution_id,
            environment: None,
        }
    }
    pub fn current() -> Option<Self> {
        ACTIVE
            .try_with(Clone::clone)
            .ok()
            .or_else(|| BLOCKING.with(|context| context.borrow().clone()))
    }
    pub async fn scope<F: Future>(self, future: F) -> F::Output {
        ACTIVE.scope(self, future).await
    }
    /// Consume only the root bound to this native execution, once, after exit.
    pub fn take_cargo(&self) -> Option<CargoObservation> {
        #[cfg(not(windows))]
        return None;
        #[cfg(windows)]
        {
            let (start, channel) = {
                let mut details = self.recorder.details.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let root = details.roots.iter_mut().find(|r| r.cargo.is_some()
                    && r.creation.execution_id.as_ref() == Some(&self.execution_id))?;
                (Arc::clone(&root.creation), root.cargo.take()?)
            };
            let (channel_status, writer_pid, attempted, rows) = match channel.map(cargo::Channel::read) {
                None => (CargoChannelStatus::Unavailable, None, None, Vec::new()),
                Some((0, _, rows)) => (CargoChannelStatus::Unclaimed, None, None, rows),
                Some((writer, count, rows)) => {
                    (CargoChannelStatus::Claimed, Some(writer), Some(count), rows)
                }
            };
            Some(CargoObservation {
                version: 1,
                instance_id: start.instance_id.clone(),
                execution_id: start.execution_id.clone(),
                root_pid: start.os_pid,
                channel_status,
                writer_pid,
                attempted,
                rows,
            })
        }
    }

    pub fn snapshot(&self) -> ProcessStartSnapshot {
        let mut snapshot = self.recorder.snapshot();
        if snapshot.roots.iter().all(|root| root.environment.is_none()) {
            snapshot.unobserved_launch_environment = self.environment.as_deref().cloned();
        }
        snapshot
    }
    pub async fn scope_environment<F: Future>(
        environment: crate::environment_receipt::LaunchEnvironment,
        future: F,
    ) -> F::Output {
        match Self::current() {
            Some(mut context) => {
                context.environment = Some(Arc::new(environment));
                context.scope(future).await
            }
            None => future.await,
        }
    }
    pub fn scope_sync<T>(context: Option<Self>, operation: impl FnOnce() -> T) -> T {
        struct Restore(Option<ProcessObservationContext>);
        impl Drop for Restore {
            fn drop(&mut self) {
                BLOCKING.with(|context| context.replace(self.0.take()));
            }
        }
        let _restore = Restore(BLOCKING.with(|slot| slot.replace(context)));
        operation()
    }
}

#[derive(Debug)]
struct ObservedProcessState {
    creation: Arc<ProcessStart>,
    cleanup: Mutex<RootCleanup>,
}

#[derive(Debug, Clone, Default)]
pub struct ObservedProcess {
    state: Option<Arc<ObservedProcessState>>,
}

impl ObservedProcess {
    /// Shared service references are not process births.
    pub fn reference(&self) {
        if let (Some(state), Some(context)) =
            (self.state.as_ref(), ProcessObservationContext::current())
        {
            context.recorder.record_reference(state);
        }
    }

    /// Separate evidence: dropping a handle is not proof of cleanup/reaping.
    pub fn cleanup_observed(&self, outcome: &'static str) {
        self.update_cleanup(|cleanup| cleanup.outcome = Some(outcome));
    }

    /// A native root wait establishes no fact about its descendants.
    pub fn root_reaped(&self) {
        self.cleanup_observed("root_reaped; descendants_unknown");
    }

    #[cfg(windows)]
    pub(crate) fn contained_windows_job_emptied(&self) {
        self.update_cleanup(|cleanup| {
            cleanup.descendant = Some(DescendantCleanupObservation::ContainedWindowsJobEmpty);
        });
    }

    fn update_cleanup(&self, update: impl FnOnce(&mut RootCleanup)) {
        if let Some(state) = &self.state {
            let mut cleanup = state
                .cleanup
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            update(&mut cleanup);
        }
    }
}

/// Call immediately after successful OS creation/remote acknowledgment, before
/// containment or pipe setup. For a local OS PID, the caller must still own the
/// newly created process, so it cannot have been recycled. Failed creation,
/// polls and reuse must not call this.
pub fn observe_process_start(
    producer: &'static str,
    role: ProcessRole,
    os_pid: Option<u32>,
    backend_identity: Option<String>,
) -> ObservedProcess {
    let observed_at_unix_ms = unix_ms();
    let context = ProcessObservationContext::current();
    let instance_id = format!(
        "{}-{}",
        *RECORDER_ID,
        NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed)
    );
    let environment = context
        .as_ref()
        .filter(|_| role == ProcessRole::RequestedRoot)
        .and_then(|context| context.environment.as_deref())
        .cloned();
    let image_requested = context
        .as_ref()
        .is_some_and(|context| context.environment.is_some());
    // Snapshot the local image while the creation owner still pins this PID.
    let resolved_executable = if backend_identity.is_none() && image_requested {
        os_pid.and_then(crate::environment_receipt::executable_for_pid)
    } else {
        None
    };
    let start = ProcessStart {
        executable_identity: crate::environment_receipt::ExecutableIdentity::observed(
            resolved_executable.as_deref(),
            environment.as_ref(),
        ),
        resolved_executable,
        environment,
        instance_id,
        execution_id: context.as_ref().map(|c| c.execution_id.clone()),
        producer: producer.into(),
        role,
        os_pid,
        provenance: if backend_identity.is_some() {
            ProcessProvenance::BackendAcknowledgment
        } else {
            ProcessProvenance::LocalOsCreation
        },
        backend_identity,
        observed_at_unix_ms,
        cleanup_observation: None,
        descendant_cleanup_observation: None,
    };
    // Keep birth/cleanup observation memory-only: logging or filesystem I/O at
    // this boundary must not delay containment, cleanup, or process delivery.
    let state = Arc::new(ObservedProcessState {
        creation: Arc::new(start),
        cleanup: Mutex::default(),
    });
    if let Some(context) = context {
        context
            .recorder
            .record_birth(Arc::clone(&state.creation), &state);
    }
    ObservedProcess { state: Some(state) }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .unwrap_or_default()
}

