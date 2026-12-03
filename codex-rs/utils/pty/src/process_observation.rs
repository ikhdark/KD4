//! Root observations at successful creation boundaries, not a launcher.
//! Counts cover only instrumented roots; opaque descendants remain unknown.
use std::cell::RefCell;
use std::future::Future;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use serde::Serialize;

const DETAIL_LIMIT: usize = 256;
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
    pub provenance: String,
    pub observed_at_unix_ms: u64,
    pub cleanup_observation: Option<String>,
    /// Separate native containment evidence, not an inference from root exit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub descendant_cleanup_observation: Option<DescendantCleanupObservation>,
    /// Present only for a pre-started root: when its launch was handed to this
    /// scope. `observed_at_unix_ms` remains the actual creation time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff_at_unix_ms: Option<u64>,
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
                .map(|observation| observation.canonical_creation().as_ref().clone())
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
            details.roots.push(RecordedRoot {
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
struct AdoptedProcessStart {
    recorder: Weak<ProcessStartRecorder>,
    creation: Arc<ProcessStart>,
}

#[derive(Debug)]
struct ObservedProcessState {
    creation: Arc<ProcessStart>,
    original_recorder: Option<Weak<ProcessStartRecorder>>,
    adopted: OnceLock<AdoptedProcessStart>,
    unscoped_executable: Option<String>,
    // This state exists before any recorder binds. Birth observations use
    // this same cleanup slot, so adoption cannot race a separate transfer.
    cleanup: Mutex<RootCleanup>,
}

impl ObservedProcessState {
    fn canonical_creation(&self) -> &Arc<ProcessStart> {
        self.adopted
            .get()
            .map_or(&self.creation, |adopted| &adopted.creation)
    }

    fn adopt(
        self: &Arc<Self>,
        context: &ProcessObservationContext,
        recorder: Weak<ProcessStartRecorder>,
    ) -> AdoptedProcessStart {
        let mut start = self.creation.as_ref().clone();
        start.environment = context
            .environment
            .as_deref()
            .filter(|_| start.role == ProcessRole::RequestedRoot)
            .cloned();
        start.resolved_executable = start
            .environment
            .as_ref()
            .and(self.unscoped_executable.as_ref())
            .cloned();
        start.executable_identity = crate::environment_receipt::ExecutableIdentity::observed(
            start.resolved_executable.as_deref(),
            start.environment.as_ref(),
        );
        start.execution_id = Some(context.execution_id.clone());
        start.handoff_at_unix_ms = Some(unix_ms());
        let creation = Arc::new(start);
        context.recorder.record_birth(Arc::clone(&creation), self);
        AdoptedProcessStart { recorder, creation }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ObservedProcess {
    state: Option<Arc<ObservedProcessState>>,
}

impl ObservedProcess {
    /// Attribute a pre-started root, created outside any scope, to the current
    /// scope when its launch is handed to that scope's call: one start of its
    /// role with this scope's environment, executable identity and execution
    /// ID, the original creation time and the hand-off time. Cleanup stays
    /// with the scope that recorded the birth. A later scope gets only a
    /// reference, even if the original recorder no longer exists.
    pub fn adopt_into_current_scope(&self) {
        let (Some(state), Some(context)) =
            (self.state.as_ref(), ProcessObservationContext::current())
        else {
            return;
        };
        let current = Arc::downgrade(&context.recorder);
        let original = state.original_recorder.as_ref().unwrap_or_else(|| {
            &state
                .adopted
                .get_or_init(|| state.adopt(&context, current.clone()))
                .recorder
        });
        // A dead original recorder is still a historical binding.
        if !original.ptr_eq(&current) {
            context.recorder.record_reference(state);
        }
    }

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
    let may_be_adopted = context.is_none() && role == ProcessRole::RequestedRoot;
    // Snapshot the local image while the creation owner still pins this PID;
    // adoption publishes saved evidence and never opens a historical PID.
    let image = if backend_identity.is_none() && (image_requested || may_be_adopted) {
        os_pid.and_then(crate::environment_receipt::executable_for_pid)
    } else {
        None
    };
    let (resolved_executable, unscoped_executable) = if may_be_adopted {
        (None, image)
    } else {
        (image, None)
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
            "backend_acknowledgment"
        } else {
            "local_os_creation"
        }
        .into(),
        backend_identity,
        observed_at_unix_ms,
        cleanup_observation: None,
        descendant_cleanup_observation: None,
        handoff_at_unix_ms: None,
    };
    // Keep birth/cleanup observation memory-only: logging or filesystem I/O at
    // this boundary must not delay containment, cleanup, or process delivery.
    let state = Arc::new(ObservedProcessState {
        creation: Arc::new(start),
        original_recorder: context.as_ref().map(|c| Arc::downgrade(&c.recorder)),
        adopted: OnceLock::new(),
        unscoped_executable,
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

