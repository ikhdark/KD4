use std::ffi::OsString;
use std::io;
use std::path::Path;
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
use codex_code_mode_protocol::host::MAX_OPEN_SESSIONS;
use codex_code_mode_protocol::host::SESSION_OPEN_CAPACITY;
use codex_code_mode_protocol::host::SessionId;
use futures::FutureExt;
use tokio::sync::Semaphore;
use tokio::sync::watch;

use self::connection::Connection;
use self::connection::ControlRequestError;
use self::connection::RemoteSession;
use self::connection::SessionCleanup;
use crate::NoopCodeModeSessionDelegate;

mod connection;

const CODE_MODE_HOST_PATH_ENV: &str = "CODEX_CODE_MODE_HOST_PATH";
const LOST_CELL_WAIT_NOTICE: &str = "The Code Mode host process exited and was replaced. The requested cell belongs to the lost runtime, so a live-cell wait cannot establish its final outcome. It may have completed nested effects; do not replay the cell. Stored values are lost unless committed by completed persist cells; supported terminal-receipt recovery remains available. Rebuild required state before starting new work.";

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
        let host_program = &self.hosts.lanes[0].host_program;
        locate_host_program(host_program).map(|_| ())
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

/// Used when `features.code_mode_host` is off: Codex never runs cells in its
/// own process, so no session can be created.
pub struct DisabledCodeModeSessionProvider;

impl CodeModeSessionProvider for DisabledCodeModeSessionProvider {
    fn availability(&self) -> Result<(), String> {
        Err("code-mode host is disabled".to_string())
    }

    fn create_session<'a>(
        &'a self,
        _delegate: Arc<dyn CodeModeSessionDelegate>,
    ) -> CodeModeSessionProviderFuture<'a> {
        Box::pin(async { Err("code-mode host is disabled".to_string()) })
    }
}

struct ProcessHosts {
    // The second host starts only on session pressure. Bound the total host
    // count as well as each host's retained storage and execution capacity.
    lanes: [Arc<OwnedProcessHost>; 2],
    next_session_id: AtomicU64,
}

impl ProcessHosts {
    fn new(host_program: PathBuf) -> Self {
        Self {
            lanes: [
                Arc::new(OwnedProcessHost::new(host_program.clone())),
                Arc::new(OwnedProcessHost::new(host_program)),
            ],
            next_session_id: AtomicU64::new(1),
        }
    }

    fn in_preferred_order<'a>(
        &'a self,
        preferred: Option<&'a Arc<OwnedProcessHost>>,
    ) -> impl Iterator<Item = &'a Arc<OwnedProcessHost>> {
        preferred.into_iter().chain(
            self.lanes
                .iter()
                .filter(move |host| !preferred.is_some_and(|preferred| Arc::ptr_eq(preferred, host))),
        )
    }

    fn allocate_session_id(&self) -> SessionId {
        let value = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        match SessionId::new(format!("session-{value}")) {
            Ok(session_id) => session_id,
            Err(_) => unreachable!("a generated code-mode session ID is nonempty"),
        }
    }
}

struct OwnedProcessHost {
    host_program: PathBuf,
    state: StdMutex<OwnedProcessHostState>,
    spawn_permit: Semaphore,
}

#[derive(Default)]
struct OwnedProcessHostState {
    connection: Option<Arc<Connection>>,
    active_sessions: usize,
    /// Counts failed spawns so callers queued behind one share its error.
    failed_spawns: u64,
    last_spawn_error: Option<String>,
}

struct HostSessionLease {
    process_host: Arc<OwnedProcessHost>,
}

impl OwnedProcessHost {
    fn new(host_program: PathBuf) -> Self {
        Self {
            host_program,
            state: StdMutex::new(OwnedProcessHostState::default()),
            spawn_permit: Semaphore::new(/*permits*/ 1),
        }
    }

    async fn connection(&self) -> Result<Arc<Connection>, String> {
        if let Some(connection) = self.live_connection() {
            connection.observe_reference();
            return Ok(connection);
        }
        let observed_failures = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .failed_spawns;

        let _spawn_permit = self
            .spawn_permit
            .acquire()
            .await
            .map_err(|_| "code-mode host spawn coordinator closed".to_string())?;
        if let Some(connection) = self.live_connection() {
            connection.observe_reference();
            return Ok(connection);
        }
        {
            // A spawn that failed while this caller waited is its answer too;
            // retrying would make each queued caller wait out another
            // handshake timeout. Later callers still retry.
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.failed_spawns != observed_failures
                && let Some(error) = state.last_spawn_error.as_ref()
            {
                return Err(error.clone());
            }
        }
        let spawned = match locate_host_program(&self.host_program) {
            Ok(program) => Connection::spawn(&program).await,
            Err(error) => Err(error),
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match spawned {
            Ok(connection) => {
                let connection = Arc::new(connection);
                let displaced = state.connection.replace(Arc::clone(&connection));
                state.last_spawn_error = None;
                drop(state);
                drop(displaced);
                Ok(connection)
            }
            Err(error) => {
                state.failed_spawns += 1;
                state.last_spawn_error = Some(error.clone());
                Err(error)
            }
        }
    }

    fn live_connection(&self) -> Option<Arc<Connection>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .connection
            .as_ref()
            .filter(|connection| connection.is_alive())
            .cloned()
    }

    fn try_acquire_session(self: &Arc<Self>) -> Option<HostSessionLease> {
        // Reserve before sending OpenSession so concurrent callers do not
        // all select the same remaining slot. The remote host still enforces
        // its own cap, including abandoned opens it is still cleaning up.
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.active_sessions >= MAX_OPEN_SESSIONS {
            return None;
        }
        state.active_sessions += 1;
        Some(HostSessionLease {
            process_host: Arc::clone(self),
        })
    }
}

impl Drop for HostSessionLease {
    fn drop(&mut self) {
        let connection = {
            let mut state = self
                .process_host
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            debug_assert!(
                state.active_sessions > 0,
                "code-mode host session lease count underflow"
            );
            state.active_sessions = state.active_sessions.saturating_sub(1);
            if state.active_sessions == 0 {
                state.connection.take()
            } else {
                None
            }
        };
        drop(connection);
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
    pub fn new() -> Self {
        Self::with_hosts(
            Arc::new(NoopCodeModeSessionDelegate),
            Arc::new(ProcessHosts::new(default_host_program())),
        )
    }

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

    async fn connection(&self) -> Result<SessionBinding, String> {
        self.inner.connection().await
    }

    pub async fn execute(&self, request: ExecuteRequest) -> Result<StartedCell, String> {
        let attempt = self.inner.begin_execute_attempt()?;
        let binding = self.connection().await?;
        if self.inner.acknowledge_runtime_loss(Some(attempt)) {
            return Err(RUNTIME_REPLACED_NOTICE.to_string());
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
                return Err("code mode session is shutting down".into());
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

    pub async fn shutdown(&self) -> Result<(), String> {
        tokio::time::timeout(
            std::time::Duration::from_secs(15),
            wait_for_watch(self.inner.request_shutdown()),
        )
        .await
        .map_err(|_| codex_code_mode_protocol::host::SESSION_SHUTDOWN_PENDING.to_string())?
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

    async fn connection(self: &Arc<Self>) -> Result<SessionBinding, String> {
        self.runtime.get_or_init(tokio::runtime::Handle::current);
        loop {
            if self.shutdown_requested.load(Ordering::Acquire) {
                return Err("code mode session is shutting down".to_string());
            }
            let (result_rx, start) = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match &*state {
                    SessionState::New => {
                        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
                        let remote = RemoteSession {
                            id: self.hosts.allocate_session_id(),
                            generation,
                        };
                        let (result_tx, result_rx) = watch::channel(None);
                        *state = SessionState::Opening {
                            remote: remote.clone(),
                            result_rx: result_rx.clone(),
                        };
                        (result_rx, Some((remote, result_tx)))
                    }
                    SessionState::Opening { result_rx, .. } => (result_rx.clone(), None),
                    SessionState::Open(binding) if binding.connection.is_alive() => {
                        return Ok(binding.clone());
                    }
                    SessionState::Open(binding) => {
                        if self.executed_generation.load(Ordering::Acquire)
                            == binding.remote.generation
                            || self.pending_executions.lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .contains_key(&binding.remote.generation)
                        {
                            self.note_runtime_loss(binding.remote.generation);
                        }
                        self.retain_cleanup(binding);
                        *state = SessionState::New;
                        continue;
                    }
                    SessionState::Closing | SessionState::Closed => {
                        return Err("code mode session is shutting down".to_string());
                    }
                }
            };
            if let Some((remote, result_tx)) = start {
                let inner = Arc::clone(self);
                tokio::spawn(async move {
                    inner.open(remote, result_tx).await;
                });
            }
            return wait_for_watch(result_rx).await;
        }
    }

    async fn open(
        self: Arc<Self>,
        remote: RemoteSession,
        result_tx: watch::Sender<Option<Result<SessionBinding, String>>>,
    ) {
        let result = self.open_on_available_host(&remote).await;
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if matches!(
                &*state,
                SessionState::Opening {
                    remote: opening_remote,
                    ..
                } if opening_remote == &remote
            ) {
                *state = match &result {
                    Ok(binding) => SessionState::Open(binding.clone()),
                    Err(_) => SessionState::New,
                };
            }
        }
        result_tx.send_replace(Some(result));
    }

    async fn open_on_available_host(&self, remote: &RemoteSession) -> Result<SessionBinding, String> {
        let preferred = self
            .host_lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|lease| Arc::clone(&lease.process_host));
        for host in self.hosts.in_preferred_order(preferred.as_ref()) {
            let lease = if preferred.as_ref().is_some_and(|current| Arc::ptr_eq(current, host)) {
                None // Reuse the logical session's reservation during recovery.
            } else if let Some(lease) = host.try_acquire_session() {
                Some(lease)
            } else {
                continue;
            };
            let connection = host.connection().await?;
            let cleanup = match connection
                .open_session(remote.clone(), Arc::clone(&self.delegate))
                .await
            {
                Ok(cleanup) => cleanup,
                // A pre-admission rejection is the only remote failure that
                // may route elsewhere. A timeout could still own a session.
                Err(err) if err == SESSION_OPEN_CAPACITY => continue,
                Err(err) => return Err(err),
            };
            if let Some(lease) = lease {
                let released = self
                    .host_lease
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .replace(lease);
                drop(released);
            }
            return Ok(SessionBinding {
                connection,
                remote: remote.clone(),
                cleanup,
            });
        }
        Err(
            "Code Mode session capacity is full. Close unused threads and retry. No new cell started."
                .to_string(),
        )
    }

    fn request_shutdown(self: &Arc<Self>) -> ShutdownResultReceiver {
        self.shutdown_requested.store(true, Ordering::Release);
        self.pending_waits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        let mut shutdown_result = self
            .shutdown_result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(result_rx) = shutdown_result.as_ref() {
            return result_rx.clone();
        }
        let (result_tx, result_rx) = watch::channel(None);
        *shutdown_result = Some(result_rx.clone());
        let inner = Arc::clone(self);
        tokio::spawn(async move {
            let result = inner.drive_shutdown().await;
            result_tx.send_replace(Some(result));
        });
        result_rx
    }

    async fn drive_shutdown(self: &Arc<Self>) -> Result<(), String> {
        let result = loop {
            let action = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match &*state {
                    SessionState::New => {
                        *state = SessionState::Closing;
                        ShutdownAction::Finish
                    }
                    SessionState::Opening { result_rx, .. } => {
                        ShutdownAction::WaitForOpen(result_rx.clone())
                    }
                    SessionState::Open(binding) if !binding.connection.is_alive() => {
                        // Another session can replace the shared connection while
                        // this binding's accepted stdout is still draining.
                        let action = ShutdownAction::WaitForSessionCleanup {
                            cleanup: binding.cleanup.clone(),
                            connection: Arc::clone(&binding.connection),
                        };
                        *state = SessionState::Closing;
                        action
                    }
                    SessionState::Open(binding) => {
                        let binding = binding.clone();
                        *state = SessionState::Closing;
                        ShutdownAction::Close(binding)
                    }
                    SessionState::Closing => {
                        return Err("code-mode session shutdown driver entered twice".to_string());
                    }
                    SessionState::Closed => return Ok(()),
                }
            };
            match action {
                ShutdownAction::WaitForOpen(mut result_rx) => {
                    if result_rx.wait_for(Option::is_some).await.is_err() {
                        let mut state = self
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        // The opener publishes state before its result. Only
                        // claim the opening whose sender closed without a result.
                        if matches!(&*state, SessionState::Opening { result_rx: current, .. }
                            if current.same_channel(&result_rx))
                        {
                            *state = SessionState::Closing;
                            break Err(
                                "code-mode session opening stopped before publishing a result"
                                    .to_string(),
                            );
                        }
                    }
                }
                ShutdownAction::Finish => break Ok(()),
                ShutdownAction::WaitForSessionCleanup {
                    cleanup,
                    connection,
                } => {
                    cleanup.wait().await;
                    drop(connection);
                    self.wait_for_retired_cleanups().await;
                    self.transition_to_closed();
                    return Ok(());
                }
                ShutdownAction::Close(binding) => {
                    let jitter = std::collections::hash_map::RandomState::new();
                    let mut retry = 0u32;
                    let result = loop {
                        let result = binding
                            .connection
                            .shutdown_session(binding.remote.clone())
                            .await;
                        if matches!(&result, Err(ControlRequestError::SubmissionTimeout(_)))
                            || matches!(&result, Err(ControlRequestError::Failed(error))
                                if error == codex_code_mode_protocol::host::SESSION_SHUTDOWN_PENDING)
                        {
                            // Only re-observe close, never execution. The owned
                            // driver and host lease survive an observer timeout.
                            let ceiling = 100u64.saturating_mul(1u64 << retry.min(5)).min(2_000);
                            let delay = ceiling / 2 + std::hash::BuildHasher::hash_one(&jitter, retry)
                                % (ceiling / 2 + 1);
                            retry = retry.saturating_add(1);
                            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                            continue;
                        }
                        break result;
                    };
                    if result.is_err() {
                        binding.cleanup.wait().await;
                    }
                    self.wait_for_retired_cleanups().await;
                    self.transition_to_closed();
                    return result.map_err(ControlRequestError::into_message);
                }
            }
        };
        self.wait_for_retired_cleanups().await;
        self.transition_to_closed();
        result
    }

    fn transition_to_closed(&self) {
        let lease = self
            .host_lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        drop(lease);
        *self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SessionState::Closed;
    }

    fn retain_cleanup(&self, binding: &SessionBinding) {
        let mut retired = self
            .retired_cleanups
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        retired.retain(|(cleanup, _)| !cleanup.is_complete());
        if !binding.cleanup.is_complete() {
            retired.push((binding.cleanup.clone(), Arc::clone(&binding.connection)));
        }
    }

    async fn wait_for_retired_cleanups(&self) {
        let retired = std::mem::take(
            &mut *self
                .retired_cleanups
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for (cleanup, connection) in retired {
            cleanup.wait().await;
            drop(connection);
        }
    }
}

enum ShutdownAction {
    WaitForOpen(watch::Receiver<Option<Result<SessionBinding, String>>>),
    Finish,
    WaitForSessionCleanup {
        cleanup: SessionCleanup,
        connection: Arc<Connection>,
    },
    Close(SessionBinding),
}

async fn wait_for_watch<T>(
    mut result_rx: watch::Receiver<Option<Result<T, String>>>,
) -> Result<T, String>
where
    T: Clone,
{
    loop {
        if let Some(result) = result_rx.borrow().clone() {
            return result;
        }
        result_rx
            .changed()
            .await
            .map_err(|_| "code-mode session transition stopped".to_string())?;
    }
}

impl Drop for ProcessOwnedCodeModeSession {
    fn drop(&mut self) {
        // A Send session may be dropped on a thread that has not entered Tokio.
        // Keep cleanup on the runtime that owns its connection and host tasks.
        if let Some(runtime) = self
            .inner
            .runtime
            .get()
            .cloned()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
        {
            let _entered = runtime.enter();
            self.inner.request_shutdown();
        }
    }
}

impl Default for ProcessOwnedCodeModeSession {
    fn default() -> Self {
        Self::new()
    }
}

impl CodeModeSession for ProcessOwnedCodeModeSession {
    fn execute<'a>(
        &'a self,
        request: ExecuteRequest,
    ) -> CodeModeSessionResultFuture<'a, StartedCell> {
        Box::pin(ProcessOwnedCodeModeSession::execute(self, request))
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

fn default_host_program() -> PathBuf {
    resolve_host_program(
        std::env::var_os(CODE_MODE_HOST_PATH_ENV),
        std::env::current_exe(),
    )
}

fn resolve_host_program(
    override_path: Option<OsString>,
    current_exe: io::Result<PathBuf>,
) -> PathBuf {
    if let Some(path) = override_path {
        return PathBuf::from(path);
    }
    let executable_name = format!("codex-code-mode-host{}", std::env::consts::EXE_SUFFIX);
    if let Ok(current_exe) = current_exe
        && let Some(parent) = current_exe.parent()
    {
        return parent.join(&executable_name);
    }
    PathBuf::from(executable_name)
}

fn locate_host_program(program: &Path) -> Result<PathBuf, String> {
    which::which(program).map_err(|error| {
        format!("failed to locate code-mode host {}: {error}", program.display())
    })
}
