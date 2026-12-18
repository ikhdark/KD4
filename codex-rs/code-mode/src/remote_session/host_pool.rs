//! Shared host selection and capacity leases for logical sessions.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use codex_code_mode_protocol::CodeModeSessionDelegate;
use codex_code_mode_protocol::host::MAX_OPEN_SESSIONS;
use codex_code_mode_protocol::host::SESSION_OPEN_CAPACITY;
use codex_code_mode_protocol::host::SessionId;
use tokio::sync::Semaphore;

use super::SessionBinding;
use super::connection::Connection;
use super::connection::RemoteSession;

const CODE_MODE_HOST_PATH_ENV: &str = "CODEX_CODE_MODE_HOST_PATH";

pub(super) struct ProcessHosts {
    // The second host starts only on session pressure. Bound the total host
    // count as well as each host's retained storage and execution capacity.
    lanes: [Arc<OwnedProcessHost>; 2],
    next_session_id: AtomicU64,
}

impl ProcessHosts {
    pub(super) fn new(host_program: PathBuf) -> Self {
        Self {
            lanes: [
                Arc::new(OwnedProcessHost::new(host_program.clone())),
                Arc::new(OwnedProcessHost::new(host_program)),
            ],
            next_session_id: AtomicU64::new(1),
        }
    }

    pub(super) fn availability(&self) -> Result<(), String> {
        locate_host_program(&self.lanes[0].host_program).map(|_| ())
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

    pub(super) fn allocate_session_id(&self) -> SessionId {
        let value = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        match SessionId::new(format!("session-{value}")) {
            Ok(session_id) => session_id,
            Err(_) => unreachable!("a generated code-mode session ID is nonempty"),
        }
    }

    pub(super) async fn open_session(
        &self,
        remote: &RemoteSession,
        delegate: &Arc<dyn CodeModeSessionDelegate>,
        host_lease: &StdMutex<Option<HostSessionLease>>,
    ) -> Result<SessionBinding, String> {
        let preferred = host_lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|lease| Arc::clone(&lease.process_host));
        for host in self.in_preferred_order(preferred.as_ref()) {
            let lease = if preferred.as_ref().is_some_and(|current| Arc::ptr_eq(current, host)) {
                None // Reuse the logical session's reservation during recovery.
            } else if let Some(lease) = host.try_acquire_session() {
                Some(lease)
            } else {
                continue;
            };
            let connection = host.connection().await?;
            let cleanup = match connection
                .open_session(remote.clone(), Arc::clone(delegate))
                .await
            {
                Ok(cleanup) => cleanup,
                // A pre-admission rejection is the only remote failure that
                // may route elsewhere. A timeout could still own a session.
                Err(err) if err == SESSION_OPEN_CAPACITY => continue,
                Err(err) => return Err(err),
            };
            if let Some(lease) = lease {
                let released = host_lease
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

pub(super) struct HostSessionLease {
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

pub(super) fn default_host_program() -> PathBuf {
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
