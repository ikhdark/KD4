use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use codex_code_mode_protocol::CancellationCause;
use codex_code_mode_protocol::CellId;
use codex_code_mode_protocol::CodeModeSession;
use codex_code_mode_protocol::CodeModeSessionDelegate;
use codex_code_mode_protocol::CodeModeSessionProvider;
use codex_code_mode_protocol::CodeModeSessionProviderFuture;
use codex_code_mode_protocol::CodeModeSessionResultFuture;
use codex_code_mode_protocol::ExecuteRequest;
use codex_code_mode_protocol::RUNTIME_REPLACED_NOTICE;
use codex_code_mode_protocol::ReceiptRecovery;
use codex_code_mode_protocol::StartedCell;
use codex_code_mode_protocol::WaitOutcome;
use codex_code_mode_protocol::WaitRequest;
use futures::FutureExt;
use tokio::sync::watch;

use self::connection::Connection;
use self::connection::RemoteSession;
use self::connection::SessionCleanup;
use self::host_pool::HostSessionLease;
use self::host_pool::ProcessHosts;
use self::host_pool::default_host_program;

mod connection;
mod host_pool;
mod lifecycle;

use codex_code_mode_protocol::SESSION_SHUTTING_DOWN;
const LOST_CELL_WAIT_NOTICE: &str = "The Code Mode host process exited and was replaced. The requested cell belongs to the lost runtime, so a live-cell wait cannot establish its final outcome. It may have completed nested effects; do not replay the cell. Recover supported terminal receipts and reconcile uncertain effects. Eligible snapshots restore automatically. Check notices and listKeys(); rebuild only missing state.";

type ShutdownResultReceiver = watch::Receiver<Option<Result<(), String>>>;
type PendingWait = Arc<tokio::sync::Mutex<Option<RetainedWait>>>;

/// A cell wait the session keeps receiving after its observer drops.
struct RetainedWait {
    future: CodeModeSessionResultFuture<'static, WaitOutcome>,
    /// Asks the host to release this observation while it is still received.
    release: tokio_util::sync::CancellationToken,
    recovery: Option<ReceiptRecovery>,
}

/// Creates code-mode sessions on a primary host and one bounded overflow host.
pub struct ProcessOwnedCodeModeSessionProvider {
    hosts: Arc<ProcessHosts>,
}

impl ProcessOwnedCodeModeSessionProvider {
    pub fn with_host_program(host_program: PathBuf) -> Self {
        Self {
            hosts: Arc::new(ProcessHosts::new(host_program)),
        }
    }
}

impl Default for ProcessOwnedCodeModeSessionProvider {
    fn default() -> Self {
        Self::with_host_program(default_host_program())
    }
}

impl CodeModeSessionProvider for ProcessOwnedCodeModeSessionProvider {
    fn availability(&self) -> Result<(), String> {
        self.hosts.availability()
    }

    fn create_session<'a>(
        &'a self,
        delegate: Arc<dyn CodeModeSessionDelegate>,
    ) -> CodeModeSessionProviderFuture<'a> {
        let session = ProcessOwnedCodeModeSession::with_hosts(delegate, Arc::clone(&self.hosts));
        Box::pin(async move {
            session.connection().await?;
            let session: Arc<dyn CodeModeSession> = Arc::new(session);
            Ok(session)
        })
    }
}

enum SessionState {
    New,
    Opening {
        remote: RemoteSession,
        result_rx: watch::Receiver<Option<Result<SessionBinding, String>>>,
    },
    Open(SessionBinding),
    Closing,
    Closed,
}

#[derive(Clone)]
struct SessionBinding {
    connection: Arc<Connection>,
    remote: RemoteSession,
    cleanup: SessionCleanup,
}

#[derive(Default)]
struct RuntimeRecovery {
    issued_attempts: u64,
    refuse_through: u64,
    lost_generation: u64,
    pending: bool,
}

// Admission runs under the same binding lock as replacement. The receipt
// callback owns this registration until acknowledgement, uncertainty or refusal.
struct ExecuteAdmission {
    inner: Weak<SessionInner>,
    generation: u64,
    registered: AtomicBool,
}

impl ExecuteAdmission {
    fn register(&self) -> bool {
        let Some(inner) = self.inner.upgrade() else {
            return false;
        };
        let state = inner.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !matches!(&*state, SessionState::Open(binding)
            if binding.remote.generation == self.generation && binding.connection.is_alive())
        {
            return false;
        }
        let mut pending = inner.pending_executions.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *pending.entry(self.generation).or_default() += 1;
        self.registered.store(true, Ordering::Release);
        true
    }
}

impl Drop for ExecuteAdmission {
    fn drop(&mut self) {
        if self.registered.load(Ordering::Acquire)
            && let Some(inner) = self.inner.upgrade()
        {
            let mut pending = inner.pending_executions.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let std::collections::hash_map::Entry::Occupied(mut entry) = pending.entry(self.generation) {
                *entry.get_mut() -= 1;
                if *entry.get() == 0 {
                    entry.remove();
                }
            }
        }
    }
}

struct SessionInner {
    runtime: OnceLock<tokio::runtime::Handle>,
    hosts: Arc<ProcessHosts>,
    host_lease: StdMutex<Option<HostSessionLease>>,
    delegate: Arc<dyn CodeModeSessionDelegate>,
    state: StdMutex<SessionState>,
    next_generation: AtomicU64,
    /// The generation that last started or may have started a cell.
    executed_generation: AtomicU64,
    pending_executions: StdMutex<std::collections::HashMap<u64, usize>>,
    /// A loss notice fences every execute already issued when it is observed.
    /// Only a new call after that observation may enter the replacement runtime.
    recovery: StdMutex<RuntimeRecovery>,
    shutdown_requested: AtomicBool,
    shutdown_result: StdMutex<Option<ShutdownResultReceiver>>,
    // Retiring a binding must not drop the last connection owner while its
    // supervisor still drains accepted stdout responses.
    retired_cleanups: StdMutex<Vec<(SessionCleanup, Arc<Connection>)>>,
    // Keep the receiving future, not just a successful intermediate send. A
    // steered caller can drop its observation without discarding a host yield.
    pending_waits: StdMutex<std::collections::HashMap<(u64, CellId), PendingWait>>,
}

/// A logical code-mode session assigned to a process-owned host.
pub struct ProcessOwnedCodeModeSession {
    inner: Arc<SessionInner>,
}

impl ProcessOwnedCodeModeSession {
    fn with_hosts(delegate: Arc<dyn CodeModeSessionDelegate>, hosts: Arc<ProcessHosts>) -> Self {
        Self {
            inner: Arc::new(SessionInner {
                runtime: OnceLock::new(),
                hosts,
                host_lease: StdMutex::new(None),
                delegate,
                state: StdMutex::new(SessionState::New),
                next_generation: AtomicU64::new(1),
                executed_generation: AtomicU64::new(0),
                pending_executions: StdMutex::new(std::collections::HashMap::new()),
                recovery: StdMutex::new(RuntimeRecovery::default()),
                shutdown_requested: AtomicBool::new(false),
                shutdown_result: StdMutex::new(None),
                retired_cleanups: StdMutex::new(Vec::new()),
                pending_waits: StdMutex::new(std::collections::HashMap::new()),
            }),
        }
    }

    pub async fn execute(&self, request: ExecuteRequest) -> Result<StartedCell, String> {
        self.execute_bound(request, None).await
    }

    async fn execute_bound(
        &self,
        mut request: ExecuteRequest,
        default_path: Option<PathBuf>,
    ) -> Result<StartedCell, String> {
        let attempt = self.inner.begin_execute_attempt()?;
        let binding = self.connection().await?;
        if self.inner.acknowledge_runtime_loss(Some(attempt)) {
            return Err(RUNTIME_REPLACED_NOTICE.to_string());
        }
        if binding.connection.named_state_snapshots && request.state_path.is_none() {
            request.state_path = default_path;
        }
        let admission = Arc::new(ExecuteAdmission {
            inner: Arc::downgrade(&self.inner),
            generation: binding.remote.generation,
            registered: AtomicBool::new(false),
        });
        let before = Arc::clone(&admission);
        binding.connection.execute(
            binding.remote,
            request,
            Box::new(move || before.register()),
            Box::new(move || {
                if let Some(inner) = admission.inner.upgrade() {
                    inner.record_execution_generation(admission.generation);
                }
            }),
        ).await
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "The per-cell guard owns the in-flight receiving future so a dropped observer leaves it in session custody; only waits for the same cell contend"
    )]
    pub async fn wait(&self, request: WaitRequest) -> Result<WaitOutcome, String> {
        let binding = self.connection().await?;
        if request.recovery.is_none()
            && !Connection::cell_is_current(&binding.remote, &request.cell_id)
            && self.inner.acknowledge_runtime_loss(None)
        {
            return Err(LOST_CELL_WAIT_NOTICE.to_string());
        }
        let key = (binding.remote.generation, request.cell_id.clone());
        let pending = {
            let mut waits = self
                .inner
                .pending_waits
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.inner.shutdown_requested.load(Ordering::Acquire) {
                return Err(SESSION_SHUTTING_DOWN.into());
            }
            prune_pending_waits(&mut waits, key.0);
            if !waits.contains_key(&key)
                && waits.len() >= codex_code_mode_protocol::host::MAX_IN_FLIGHT_REQUESTS
            {
                return Err(
                    "code-mode pending observation capacity reached; resume an existing cell"
                        .into(),
                );
            }
            Arc::clone(
                waits
                    .entry(key.clone())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None))),
            )
        };
        // Only this cell is serialized. Other cells and shutdown never wait on
        // this mutex; dropping the observer leaves the future in session custody.
        let mut receiving = pending.lock().await;
        let mut retained_result = None;
        if let Some(retained) = receiving.as_mut() {
            if retained.recovery != request.recovery {
                return Err("resume the earlier cell observation with its original recovery policy first".into());
            }
            // A host answer that reached the dropped observer belongs to this
            // caller. A still-held observation must not hold this wait to its
            // older yield deadline: release it, but keep receiving so a yield
            // already sent by the host is delivered rather than discarded.
            let result = match retained.future.as_mut().now_or_never() {
                Some(result) => result,
                None => {
                    retained.release.cancel();
                    retained.future.as_mut().await
                }
            };
            let released = retained.release.is_cancelled();
            *receiving = None;
            if result.is_ok() || !released {
                retained_result = Some(result);
            }
        }
        let result = match retained_result {
            Some(result) => result,
            None => {
                let release = tokio_util::sync::CancellationToken::new();
                let recovery = request.recovery.clone();
                // Await admission outside the retained future. Cancellation
                // here releases any permit assigned but not yet consumed.
                let response = binding.connection.submit_wait(
                    binding.remote, request, release.clone(),
                ).await?;
                let retained = receiving.insert(RetainedWait {
                    future: response,
                    release,
                    recovery,
                });
                let result = retained.future.as_mut().await;
                *receiving = None;
                result
            }
        };
        let mut waits = self
            .inner
            .pending_waits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if Arc::strong_count(&pending) == 2
            && waits
                .get(&key)
                .is_some_and(|current| Arc::ptr_eq(current, &pending))
        {
            waits.remove(&key);
        }
        result
    }

    pub async fn terminate(&self, cell_id: CellId) -> Result<WaitOutcome, String> {
        self.terminate_with_interrupt_cause(cell_id, None).await
    }

    async fn terminate_with_interrupt_cause(
        &self,
        cell_id: CellId,
        interrupt_cause: Option<CancellationCause>,
    ) -> Result<WaitOutcome, String> {
        let binding = self.connection().await?;
        let key = (binding.remote.generation, cell_id.clone());
        let inner = Arc::clone(&self.inner);
        // Dropping an accepted terminate retires the shared host for every
        // session, and its stall-compensated host deadline can outlast any
        // caller's own bound. Keep it in session custody until that deadline
        // settles it; a caller that stops waiting only stops observing.
        tokio::spawn(async move {
            let result = binding
                .connection
                .terminate(binding.remote, cell_id, interrupt_cause)
                .await;
            if result.is_ok() {
                inner
                    .pending_waits
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&key);
            }
            result
        })
        .await
        .unwrap_or_else(|error| Err(format!("code-mode cell termination task failed: {error}")))
    }
}

fn prune_pending_waits(
    waits: &mut std::collections::HashMap<(u64, CellId), PendingWait>,
    generation: u64,
) {
    waits.retain(|(entry_generation, _), pending| {
        // An old caller is not authority to retire a replacement host's waits.
        if *entry_generation < generation {
            return false;
        }
        // A queued observer may disappear after the completing observer left an
        // empty slot. Never block on a cell mutex while holding the map lock.
        !(Arc::strong_count(pending) == 1
            && pending.try_lock().is_ok_and(|receiving| receiving.is_none()))
    });
}

impl SessionInner {
    fn begin_execute_attempt(&self) -> Result<u64, String> {
        let mut recovery = self.recovery.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        recovery.issued_attempts = recovery.issued_attempts.checked_add(1)
            .ok_or_else(|| "code-mode execute attempt sequence exhausted".to_string())?;
        Ok(recovery.issued_attempts)
    }

    fn acknowledge_runtime_loss(&self, attempt: Option<u64>) -> bool {
        let mut recovery = self.recovery.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if recovery.pending {
            recovery.pending = false;
            recovery.refuse_through = recovery.issued_attempts;
            return true;
        }
        attempt.is_some_and(|attempt| attempt <= recovery.refuse_through)
    }

    fn note_runtime_loss(&self, generation: u64) {
        let mut recovery = self.recovery.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if generation > recovery.lost_generation {
            recovery.lost_generation = generation;
            recovery.pending = true;
        }
    }

    fn record_execution_generation(&self, generation: u64) {
        let state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // A caller holding an obsolete binding cannot erase a newer host's state.
        self.executed_generation.fetch_max(generation, Ordering::AcqRel);
        // A late start/unknown-effect receipt can follow replacement detection.
        // Serialize with rebind so that proof cannot miss the loss notification.
        if !matches!(&*state, SessionState::Open(binding) if binding.remote.generation == generation) {
            self.note_runtime_loss(generation);
        }
    }
}

impl CodeModeSession for ProcessOwnedCodeModeSession {
    fn execute<'a>(
        &'a self,
        request: ExecuteRequest,
    ) -> CodeModeSessionResultFuture<'a, StartedCell> {
        Box::pin(ProcessOwnedCodeModeSession::execute(self, request))
    }

    fn execute_with_default_state(
        &self,
        request: ExecuteRequest,
        path: Option<PathBuf>,
    ) -> CodeModeSessionResultFuture<'_, StartedCell> {
        Box::pin(self.execute_bound(request, path))
    }

    fn wait<'a>(&'a self, request: WaitRequest) -> CodeModeSessionResultFuture<'a, WaitOutcome> {
        Box::pin(ProcessOwnedCodeModeSession::wait(self, request))
    }

    fn terminate<'a>(&'a self, cell_id: CellId) -> CodeModeSessionResultFuture<'a, WaitOutcome> {
        Box::pin(ProcessOwnedCodeModeSession::terminate(self, cell_id))
    }

    fn terminate_with_interrupt_cause(
        &self,
        cell_id: CellId,
        interrupt_cause: Option<CancellationCause>,
    ) -> CodeModeSessionResultFuture<'_, WaitOutcome> {
        Box::pin(ProcessOwnedCodeModeSession::terminate_with_interrupt_cause(
            self, cell_id, interrupt_cause,
        ))
    }

    fn shutdown<'a>(&'a self) -> CodeModeSessionResultFuture<'a, ()> {
        Box::pin(ProcessOwnedCodeModeSession::shutdown(self))
    }
}
