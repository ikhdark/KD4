//! Per-session tool catalog ordering, revision lifetime, and connection-wide retention.
//! The host holds the catalog lock across session lookup and drops retired schemas after unlocking.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::Weak;

use codex_code_mode_protocol::ToolDefinition;
use codex_code_mode_protocol::host::RequestId;
use codex_code_mode_protocol::host::SessionId;
use codex_code_mode_protocol::host::WireToolCatalog;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::ToolDefinitions;

// Parsed definitions can cost more than a frame; charge them across revisions
// and sessions independently of temporary codec and request admission.
const SESSION_CATALOG_BYTES: usize = 128 * 1024 * 1024;
const CONNECTION_CATALOG_BYTES: usize = 256 * 1024 * 1024;

#[derive(Default)]
pub(super) struct CatalogState {
    sessions: HashMap<SessionId, SessionCatalog>,
    // The runtime also caches the definitions by Arc identity. A weak key
    // notices when the last real owner releases a revision, including work
    // already admitted before a replacement and the runtime's last snapshot.
    charged: Vec<(SessionId, Weak<[ToolDefinition]>, usize)>,
}

impl CatalogState {
    const CLOSING: &'static str = "code-mode session is closing; no cell started";

    pub(super) fn prepare(
        &mut self,
        session_id: &SessionId,
        request_id: RequestId,
        tools: &ToolDefinitions,
        bytes: usize,
        catalog: Option<WireToolCatalog>,
    ) -> Result<Option<(WireToolCatalog, CatalogTurn)>, String> {
        if self.sessions.get(session_id).is_some_and(|entry| entry.closing) {
            return Err(Self::CLOSING.to_string());
        }
        if bytes != 0 {
            // Bound even legacy inline definitions and pending revisions.
            self.charge(session_id, tools, bytes)?;
        }
        Ok(catalog.map(|catalog| {
            let entry = self.sessions.entry(session_id.clone()).or_default();
            let turn = CatalogTurn::enqueue(Arc::clone(&entry.order), request_id);
            (catalog, turn)
        }))
    }

    pub(super) fn resolve(
        &self,
        session_id: &SessionId,
        catalog: &WireToolCatalog,
    ) -> Result<Option<ToolDefinitions>, String> {
        let entry = self.sessions.get(session_id).filter(|entry| !entry.closing)
            .ok_or_else(|| Self::CLOSING.to_string())?;
        match entry.registration.as_ref() {
            Some((revision, _)) if catalog.register && catalog.revision <= *revision =>
                Err("stale tool catalog registration; no cell started".to_string()),
            _ if catalog.register => Ok(None),
            Some((revision, tools)) if catalog.revision == *revision => Ok(Some(Arc::clone(tools))),
            _ => Err("unknown or revoked tool catalog revision; no cell started".to_string()),
        }
    }

    pub(super) fn register(
        &mut self,
        session_id: &SessionId,
        revision: u64,
        tools: &ToolDefinitions,
    ) -> Option<(u64, ToolDefinitions)> {
        self.sessions
            .get_mut(session_id)
            .filter(|entry| !entry.closing)
            .and_then(|entry| entry.registration.replace((revision, Arc::clone(tools))))
    }

    pub(super) fn begin_close(&mut self, session_id: &SessionId) -> Option<(u64, ToolDefinitions)> {
        let entry = self.sessions.entry(session_id.clone()).or_default();
        entry.closing = true;
        entry.registration.take()
    }

    pub(super) fn remove(&mut self, session_id: &SessionId) {
        self.sessions.remove(session_id);
    }

    fn charge(
        &mut self,
        session_id: &SessionId,
        tools: &ToolDefinitions,
        bytes: usize,
    ) -> Result<(), String> {
        self.charged.retain(|(_, tools, _)| tools.strong_count() != 0);
        let (total, session_total) = self.charged.iter().fold(
            (bytes, bytes),
            |(total, session_total), (owner, _, weight)| {
                let session_total = if owner == session_id {
                    session_total.saturating_add(*weight)
                } else {
                    session_total
                };
                (total.saturating_add(*weight), session_total)
            },
        );
        if session_total > SESSION_CATALOG_BYTES || total > CONNECTION_CATALOG_BYTES {
            return Err("retained code-mode tool catalog byte limit reached; no cell started".to_string());
        }
        self.charged.push((session_id.clone(), Arc::downgrade(tools), bytes));
        Ok(())
    }
}

#[derive(Default)]
struct SessionCatalog {
    registration: Option<(u64, ToolDefinitions)>,
    closing: bool,
    order: Arc<CatalogOrder>,
}

#[derive(Default)]
struct CatalogOrder {
    queue: Mutex<VecDeque<(RequestId, Arc<Notify>)>>,
}

pub(super) struct CatalogTurn {
    order: Arc<CatalogOrder>,
    request_id: RequestId,
    ready: Arc<Notify>,
}

impl CatalogTurn {
    fn enqueue(order: Arc<CatalogOrder>, request_id: RequestId) -> Self {
        let ready = Arc::new(Notify::new());
        {
            let mut queue = order.queue.lock().unwrap_or_else(PoisonError::into_inner);
            if queue.is_empty() {
                ready.notify_one();
            }
            queue.push_back((request_id, Arc::clone(&ready)));
        }
        Self { order, request_id, ready }
    }

    pub(super) async fn wait(&self, cancellation: &CancellationToken) -> Result<(), String> {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(super::REQUEST_CANCELLED.to_string()),
            _ = self.ready.notified() => Ok(()),
        }
    }
}

impl Drop for CatalogTurn {
    fn drop(&mut self) {
        let mut queue = self.order.queue.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(position) = queue.iter().position(|(id, _)| *id == self.request_id) {
            queue.remove(position);
            if position == 0 && let Some((_, next)) = queue.front() {
                next.notify_one();
            }
        }
    }
}
