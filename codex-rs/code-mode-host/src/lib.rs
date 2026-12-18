use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use anyhow::Result;
use codex_code_mode_protocol::host::HostRequest;
use codex_code_mode_protocol::host::HostResponse;
use codex_code_mode_protocol::ExecuteRequest;
use codex_code_mode_protocol::ToolDefinition;
use codex_code_mode_protocol::host::MAX_CONTROL_REQUESTS;
use codex_code_mode_protocol::host::MAX_IN_FLIGHT_REQUESTS;
use codex_code_mode_protocol::host::MAX_OPEN_SESSIONS;
use codex_code_mode_protocol::host::MAX_PENDING_DELEGATE_REQUESTS;
use codex_code_mode_protocol::host::RequestId;
use codex_code_mode_protocol::host::SESSION_OPEN_CAPACITY;
use codex_code_mode_protocol::host::SessionId;
use codex_code_mode_protocol::host::WireExecuteRequest;
use codex_code_mode_protocol::host::WireToolCatalog;
use codex_code_mode_protocol::host::retained_tool_catalog_bytes;
use codex_code_mode_runtime::InProcessCodeModeSession;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use self::catalog::CatalogState;
use self::catalog::CatalogTurn;
use self::delegate::RemoteDelegate;
use self::peer::HostPeer;

mod catalog;
mod connection;
mod delegate;
mod peer;

const MAX_ACTIVE_CELLS: usize = 128;
// Reserve a cancellation per pending delegate and a start receipt and closure
// per admitted cell, independently of the ordinary response/data slots. A full
// queue fails every session on the connection.
const OUTGOING_FRAME_CAPACITY: usize =
    2 * MAX_IN_FLIGHT_REQUESTS
    + MAX_CONTROL_REQUESTS
    + 2 * MAX_PENDING_DELEGATE_REQUESTS
    + 2 * MAX_ACTIVE_CELLS;
const MAX_RECENT_REQUEST_IDS: usize = 4096;
const MAX_RECENT_SESSION_IDS: usize = 4096;

/// Runs one code-mode host connection over the process standard streams.
pub async fn run_stdio() -> Result<()> {
    connection::run(tokio::io::stdin(), tokio::io::stdout()).await
}

type ToolDefinitions = Arc<[ToolDefinition]>;

struct PreparedExecute {
    session: Arc<InProcessCodeModeSession>,
    session_id: SessionId,
    request: ExecuteRequest,
    catalog: Option<(WireToolCatalog, CatalogTurn)>,
}

struct HostState {
    catalogs: Mutex<CatalogState>,
    sessions: Mutex<HashMap<SessionId, Arc<InProcessCodeModeSession>>>,
    seen_session_ids: Mutex<SeenSessionIds>,
    requests: Mutex<RequestRegistry>,
    request_tasks: TaskTracker,
    request_permits: Arc<Semaphore>,
    control_request_permits: Arc<Semaphore>,
    active_cell_permits: Arc<Semaphore>,
    closing: AtomicBool,
    peer: Arc<HostPeer>,
}

impl HostState {
    fn new(peer: Arc<HostPeer>) -> Self {
        Self {
            catalogs: Mutex::new(CatalogState::default()),
            sessions: Mutex::new(HashMap::new()),
            seen_session_ids: Mutex::new(SeenSessionIds::default()),
            requests: Mutex::new(RequestRegistry::default()),
            request_tasks: TaskTracker::new(),
            request_permits: Arc::new(Semaphore::new(MAX_IN_FLIGHT_REQUESTS)),
            control_request_permits: Arc::new(Semaphore::new(MAX_CONTROL_REQUESTS)),
            active_cell_permits: Arc::new(Semaphore::new(MAX_ACTIVE_CELLS)),
            closing: AtomicBool::new(false),
            peer,
        }
    }

    fn spawn_request(
        self: &Arc<Self>,
        request_id: RequestId,
        request: HostRequest,
    ) -> Result<(), anyhow::Error> {
        let kind = RequestKind::from(&request);
        let cancellation = self
            .requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .start(request_id, kind)?;
        let permits = if kind.is_control() {
            &self.control_request_permits
        } else {
            &self.request_permits
        };
        let Ok(permit) = Arc::clone(permits).try_acquire_owned() else {
            // A refused close leaves storage owned, and the client fails every
            // session on the connection for any other close error. Report it as
            // pending so the client observes the same close again.
            let error = if matches!(request, HostRequest::ShutdownSession { .. }) {
                codex_code_mode_protocol::host::SESSION_SHUTDOWN_PENDING.to_string()
            } else {
                "code-mode host has too many in-flight requests".to_string()
            };
            self.respond(request_id, Err(error));
            self.finish_request(request_id);
            return Ok(());
        };
        let state = Arc::clone(self);
        let request_task = match request {
            HostRequest::Execute { session_id, request } => {
                let execute = match self.prepare_execute(request_id, session_id, request) {
                    Ok(execute) => execute,
                    Err(error) => {
                        self.respond(request_id, Err(error));
                        self.finish_request(request_id);
                        return Ok(());
                    }
                };
                self.request_tasks.spawn(async move {
                    let _permit = permit;
                    state.execute(request_id, execute, cancellation).await;
                    state.finish_request(request_id);
                })
            }
            request => self.request_tasks.spawn(async move {
                let _permit = permit;
                state.handle_request(request_id, request, cancellation).await;
                state.finish_request(request_id);
            }),
        };
        self.supervise_request_task(request_task);
        Ok(())
    }

    fn prepare_execute(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        mut wire: WireExecuteRequest,
    ) -> Result<PreparedExecute, String> {
        let catalog = wire.catalog.take();
        if catalog.as_ref().is_some_and(|catalog| !catalog.register)
            && !wire.enabled_tools.is_empty()
        {
            return Err("catalog references cannot carry tool definitions; no cell started".to_string());
        }
        let request = ExecuteRequest::try_from(wire)
            .map_err(|err| format!("invalid code-mode execute request: {err}"))?;
        // Conversion and sizing precede the lock, including on refused work.
        let bytes = retained_tool_catalog_bytes(&request.enabled_tools);
        let (session, catalog) = {
            let mut catalogs = self.catalogs.lock().unwrap_or_else(PoisonError::into_inner);
            let session = self.session(&session_id)?;
            let catalog = catalogs.prepare(
                &session_id,
                request_id,
                &request.enabled_tools,
                bytes,
                catalog,
            )?;
            (session, catalog)
        };
        Ok(PreparedExecute {
            session,
            session_id,
            request,
            catalog,
        })
    }

    async fn execute(
        &self,
        request_id: RequestId,
        execute: PreparedExecute,
        cancellation: CancellationToken,
    ) {
        let PreparedExecute {
            session,
            session_id,
            mut request,
            catalog,
        } = execute;
        if self.closing.load(Ordering::Acquire) {
            self.respond(
                request_id,
                Err("code-mode host is shutting down".to_string()),
            );
            return;
        }
        let registration = if let Some((catalog, turn)) = catalog {
            let resolved = match turn.wait(&cancellation).await {
                Ok(()) => self
                    .catalogs
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .resolve(&session_id, &catalog),
                Err(error) => Err(error),
            };
            match resolved {
                Ok(Some(tools)) => {
                    request.enabled_tools = tools;
                    // The reference has its immutable snapshot; later requests
                    // may resolve without waiting for this cell's admission.
                    drop(turn);
                    None
                }
                Ok(None) => Some((catalog.revision, turn)),
                Err(error) => {
                    self.respond(request_id, Err(error));
                    return;
                }
            }
        } else {
            None
        };
        let Ok(active_cell_permit) = Arc::clone(&self.active_cell_permits).try_acquire_owned() else {
            self.respond(
                request_id,
                Err("code-mode host has too many active cells".to_string()),
            );
            return;
        };
        let tools = Arc::clone(&request.enabled_tools);
        // The runtime does not suspend between publishing a cell and returning
        // Started. Cancellation or a runtime rejection leaves the catalog as-is.
        let result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err("code-mode request cancelled".to_string()),
            result = session.execute(request) => result,
        };
        match result {
            Ok(started) => {
                if let Some((revision, _turn)) = registration {
                    let retired = {
                        let mut catalogs = self.catalogs.lock().unwrap_or_else(PoisonError::into_inner);
                        catalogs.register(&session_id, revision, &tools)
                    };
                    drop(retired);
                }
                let initial_response_sent = self.peer.start_cell(
                    session_id,
                    request_id,
                    started,
                    active_cell_permit,
                    tools,
                );
                let _ = initial_response_sent.await;
            }
            Err(err) => {
                drop(registration);
                self.peer.respond_data(request_id, Err(err)).await;
            }
        }
    }

    fn supervise_request_task(&self, task: tokio::task::JoinHandle<()>) {
        let peer = Arc::clone(&self.peer);
        tokio::spawn(async move {
            if let Err(err) = task.await {
                peer.fail(format!("code-mode request task failed: {err}"));
            }
        });
    }

    async fn handle_request(
        &self,
        request_id: RequestId,
        request: HostRequest,
        cancellation: CancellationToken,
    ) {
        if self.closing.load(Ordering::Acquire) {
            self.respond(
                request_id,
                Err("code-mode host is shutting down".to_string()),
            );
            return;
        }
        match request {
            HostRequest::OpenSession { session_id } => {
                tracing::info!(?request_id, ?session_id, stage = "open_received",
                    "code-mode host lifecycle");
                let result = self
                    .open_session(session_id.clone())
                    .map(|()| HostResponse::SessionReady { session_id });
                tracing::info!(?request_id, ready = result.is_ok(), stage = "open_initialized",
                    "code-mode host lifecycle");
                self.respond(request_id, result);
            }
            HostRequest::Execute { .. } => unreachable!("execute requests are prepared before dispatch"),
            HostRequest::Wait {
                session_id,
                request,
            } => {
                let result = match self.session(&session_id) {
                    Ok(session) => {
                        session.wait_releasable(request.into(), cancellation).await.map(|outcome| {
                            HostResponse::WaitCompleted {
                                outcome: outcome.into(),
                            }
                        })
                    }
                    Err(err) => Err(err),
                };
                self.peer.respond_data(request_id, result).await;
            }
            HostRequest::Terminate {
                session_id,
                cell_id,
                interrupt_cause,
            } => {
                let result = match self.session(&session_id) {
                    Ok(session) => session
                        .terminate_with_interrupt_cause(cell_id.into(), interrupt_cause)
                        .await
                        .map(|outcome| HostResponse::WaitCompleted {
                            outcome: outcome.into(),
                        }),
                    Err(err) => Err(err),
                };
                self.peer.respond_data(request_id, result).await;
            }
            HostRequest::ShutdownSession { session_id } => {
                let (session, retired) = {
                    let mut catalogs = self.catalogs.lock().unwrap_or_else(PoisonError::into_inner);
                    let session = self.session(&session_id).ok();
                    let retired = if session.is_some() {
                        catalogs.begin_close(&session_id)
                    } else {
                        None
                    };
                    (session, retired)
                };
                // Do not destroy schemas while holding the catalog lock.
                drop(retired);
                let result = match session {
                    Some(session) => match session.shutdown().await {
                        Ok(()) => {
                            self.peer.wait_for_session_cells(&session_id).await;
                            // Same catalog -> session lock order as registration.
                            let mut catalogs = self.catalogs.lock().unwrap_or_else(PoisonError::into_inner);
                            self.sessions
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .remove(&session_id);
                            catalogs.remove(&session_id);
                            Ok(HostResponse::SessionClosed { session_id })
                        }
                        Err(err) => {
                            tracing::warn!(%err, %session_id, "session close observation expired; retaining storage custody");
                            Err(codex_code_mode_protocol::host::SESSION_SHUTDOWN_PENDING
                                .to_string())
                        }
                    },
                    None => Err(format!("unknown code-mode session {session_id}")),
                };
                self.respond(request_id, result);
            }
        }
    }

    fn open_session(&self, session_id: SessionId) -> Result<(), String> {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        if sessions.contains_key(&session_id) {
            return Err(format!(
                "code-mode session ID `{session_id}` is already open"
            ));
        }
        if self.closing.load(Ordering::Acquire) {
            return Err("code-mode host is shutting down".to_string());
        }
        if sessions.len() >= MAX_OPEN_SESSIONS {
            return Err(SESSION_OPEN_CAPACITY.to_string());
        }
        if !self
            .seen_session_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remember(session_id.clone())
        {
            return Err(format!("code-mode session ID `{session_id}` was reused"));
        }
        let delegate = Arc::new(RemoteDelegate::new(
            session_id.clone(),
            Arc::clone(&self.peer),
        ));
        let peer = Arc::downgrade(&self.peer);
        let task_failure_handler = Arc::new(move |reason| {
            if let Some(peer) = peer.upgrade() {
                peer.fail(reason);
            }
        });
        sessions.insert(
            session_id,
            Arc::new(
                InProcessCodeModeSession::with_delegate_and_task_failure_handler(
                    delegate,
                    task_failure_handler,
                ),
            ),
        );
        Ok(())
    }

    fn session(&self, session_id: &SessionId) -> Result<Arc<InProcessCodeModeSession>, String> {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(session_id)
            .cloned()
            .ok_or_else(|| format!("unknown code-mode session {session_id}"))
    }

    fn respond(&self, id: RequestId, result: Result<HostResponse, String>) {
        self.peer.respond(id, result);
    }

    fn cancel_request(&self, request_id: RequestId) {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cancel(request_id);
    }

    fn finish_request(&self, request_id: RequestId) {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .finish(request_id);
    }

    async fn disconnect(&self) {
        self.closing.store(true, Ordering::Release);
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cancel_all();
        self.request_tasks.close();
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
            .collect::<Vec<_>>();
        // At most MAX_OPEN_SESSIONS independent cleanup observations. Start
        // each before waiting on any request or on another session's storage.
        let mut cleanup = JoinSet::new();
        for (session_id, session) in sessions {
            cleanup.spawn(async move {
                let result = session.shutdown().await;
                (session_id, result)
            });
        }
        tokio::join!(self.request_tasks.wait(), async {
            while let Some(result) = cleanup.join_next().await {
                match result {
                    Ok((session_id, Err(err))) => {
                        tracing::warn!(%err, %session_id, "session shutdown incomplete at host disconnect");
                        self.peer.fail(format!("code-mode host session shutdown incomplete: {err}"));
                    }
                    Err(err) => self.peer.fail(format!("code-mode host session shutdown task failed: {err}")),
                    Ok((_, Ok(()))) => {}
                }
            }
        });
    }
}

#[derive(Clone, Copy)]
enum RequestKind {
    OpenSession,
    Execute,
    Wait,
    Terminate,
    ShutdownSession,
}

impl RequestKind {
    fn from(request: &HostRequest) -> Self {
        match request {
            HostRequest::OpenSession { .. } => Self::OpenSession,
            HostRequest::Execute { .. } => Self::Execute,
            HostRequest::Wait { .. } => Self::Wait,
            HostRequest::Terminate { .. } => Self::Terminate,
            HostRequest::ShutdownSession { .. } => Self::ShutdownSession,
        }
    }

    fn is_control(self) -> bool {
        matches!(self, Self::Terminate | Self::ShutdownSession)
    }

    fn is_cancellable(self) -> bool {
        matches!(self, Self::Execute | Self::Wait)
    }
}

struct ActiveRequest {
    kind: RequestKind,
    cancellation: CancellationToken,
}

#[derive(Default)]
struct RequestRegistry {
    active: HashMap<RequestId, ActiveRequest>,
    // Recent duplicate detection only; clients allocate fresh IDs for the
    // connection lifetime even after entries leave this bounded history.
    recent: HashSet<RequestId>,
    recent_order: VecDeque<RequestId>,
}

impl RequestRegistry {
    fn start(
        &mut self,
        request_id: RequestId,
        kind: RequestKind,
    ) -> Result<CancellationToken, anyhow::Error> {
        if self.active.contains_key(&request_id) || self.recent.contains(&request_id) {
            anyhow::bail!("duplicate code-mode request ID {request_id:?}");
        }
        let cancellation = CancellationToken::new();
        self.active.insert(
            request_id,
            ActiveRequest {
                kind,
                cancellation: cancellation.clone(),
            },
        );
        Ok(cancellation)
    }

    fn cancel(&self, request_id: RequestId) {
        if let Some(request) = self.active.get(&request_id)
            && request.kind.is_cancellable()
        {
            request.cancellation.cancel();
        }
    }

    fn finish(&mut self, request_id: RequestId) {
        if self.active.remove(&request_id).is_none() {
            return;
        }
        self.recent.insert(request_id);
        self.recent_order.push_back(request_id);
        while self.recent_order.len() > MAX_RECENT_REQUEST_IDS {
            if let Some(expired) = self.recent_order.pop_front() {
                self.recent.remove(&expired);
            }
        }
    }

    fn cancel_all(&self) {
        for request in self.active.values() {
            request.cancellation.cancel();
        }
    }
}

#[derive(Default)]
struct SeenSessionIds {
    // As with request IDs, this is bounded duplicate detection, not an ID allocator.
    ids: HashSet<SessionId>,
    order: VecDeque<SessionId>,
}

impl SeenSessionIds {
    fn remember(&mut self, session_id: SessionId) -> bool {
        if !self.ids.insert(session_id.clone()) {
            return false;
        }
        self.order.push_back(session_id);
        while self.order.len() > MAX_RECENT_SESSION_IDS {
            if let Some(expired) = self.order.pop_front() {
                self.ids.remove(&expired);
            }
        }
        true
    }
}
