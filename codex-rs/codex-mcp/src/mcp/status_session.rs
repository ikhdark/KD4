use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use codex_config::McpServerAuth;
use codex_config::McpServerTransportConfig;
use tokio::sync::Mutex;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::sync::DropGuard;

use super::CodexAppsToolsCache;
use super::EffectiveMcpServer;
use super::McpConfig;
use super::McpConnectionManager;
use super::McpRuntimeContext;
use super::McpServerStatusSnapshot;
use super::McpSnapshotDetail;
use super::collect_mcp_server_status_snapshot_impl;

const IDLE_LIMIT: Duration = Duration::from_secs(5);
const AGE_LIMIT: Duration = Duration::from_secs(30);
const MAX_ENV_BYTES: usize = 256 * 1024;

/// Retain at most one local, anonymous status client with a declared status-only
/// reuse contract in an app server.
/// Contending requests still use independently scoped, short-lived clients.
#[derive(Clone, Default)]
pub struct McpStatusSessionCache {
    pub(super) slot: Arc<Mutex<Option<RetainedStatusSession>>>,
}

/// Authority supplied by the app-server connection; not available to tools,
/// thread-scoped status, resource reads, or credential-bearing status calls.
pub struct McpStatusSessionRequest {
    peer: u64,
    connection_closed: CancellationToken,
    auth_changes: watch::Receiver<u64>,
}

impl McpStatusSessionRequest {
    pub fn new(
        peer: u64,
        connection_closed: CancellationToken,
        auth_changes: watch::Receiver<u64>,
    ) -> Self {
        Self { peer, connection_closed, auth_changes }
    }

    pub(super) fn is_current(&self) -> bool {
        !self.connection_closed.is_cancelled()
            && matches!(self.auth_changes.has_changed(), Ok(false))
    }
}

#[derive(PartialEq)]
pub(super) struct StatusKey {
    peer: u64,
    auth_revision: u64,
    pub(super) server: String,
    definition: EffectiveMcpServer,
    codex_home: PathBuf,
    program: PathBuf,
    program_modified: SystemTime,
    program_len: u64,
    // Compare the actual inherited values, not just the variable names. Never
    // log them. Explicit overrides are already covered by the definition.
    environment: Vec<(OsString, OsString)>,
}

pub(super) async fn eligible_status_key(
    config: &McpConfig,
    servers: &HashMap<String, EffectiveMcpServer>,
    request: &McpStatusSessionRequest,
) -> Option<StatusKey> {
    if !request.is_current() {
        return None;
    }
    let (server, definition, command) = servers.iter().filter_map(|(name, server)| {
        let config = server.config();
        let McpServerTransportConfig::Stdio { command, .. } = &config.transport else {
            return None;
        };
        (server.enabled()
            && !server.is_host_owned_apps()
            && config.is_local_environment()
            && matches!(config.auth, McpServerAuth::OAuth)
            && Path::new(command).is_absolute())
            .then_some((name, server, command))
    }).min_by_key(|(name, _, _)| *name)?;
    let program = tokio::fs::canonicalize(command).await.ok()?;
    let metadata = tokio::fs::metadata(&program).await.ok()?;
    if !metadata.is_file() {
        return None;
    }
    let mut environment = std::env::vars_os().collect::<Vec<_>>();
    let bytes = environment.iter().try_fold(0usize, |len, (key, value)| {
        len.checked_add(key.len())?.checked_add(value.len())
    })?;
    if bytes > MAX_ENV_BYTES || !request.is_current() {
        return None;
    }
    environment.sort_unstable();
    Some(StatusKey {
        peer: request.peer,
        auth_revision: *request.auth_changes.borrow(),
        server: server.clone(),
        definition: definition.clone(),
        codex_home: config.codex_home.clone(),
        program,
        program_modified: metadata.modified().ok()?,
        program_len: metadata.len(),
        environment,
    })
}

pub(super) struct RetainedStatusSession {
    pub(super) key: StatusKey,
    pub(super) manager: McpConnectionManager,
    pub(super) startup_guard: DropGuard,
    pub(super) max_age: Instant,
    idle_until: Instant,
    timer_id: Arc<()>,
    _timer_stop: DropGuard,
}

impl RetainedStatusSession {
    pub(super) fn matches(&self, key: Option<&StatusKey>, request: &McpStatusSessionRequest) -> bool {
        Some(&self.key) == key && request.is_current() && Instant::now() < self.idle_until
    }
}

impl McpStatusSessionCache {
    #[allow(clippy::too_many_arguments)]
    pub async fn collect(
        &self,
        config: &McpConfig,
        submit_id: String,
        runtime_context: McpRuntimeContext,
        cache: CodexAppsToolsCache,
        detail: McpSnapshotDetail,
        selected: &[String],
        request: McpStatusSessionRequest,
    ) -> McpServerStatusSnapshot {
        collect_mcp_server_status_snapshot_impl(
            config,
            None,
            submit_id,
            runtime_context,
            cache,
            detail,
            Some(selected),
            Some((self, request)),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn publish(
        &self,
        slot: &mut Option<RetainedStatusSession>,
        key: StatusKey,
        manager: McpConnectionManager,
        startup_guard: DropGuard,
        mut request: McpStatusSessionRequest,
        max_age: Option<Instant>,
    ) {
        let now = Instant::now();
        let max_age = max_age.unwrap_or(now + AGE_LIMIT);
        if now >= max_age || !request.is_current() {
            return;
        }
        let idle_until = max_age.min(now + IDLE_LIMIT);
        let timer_id = Arc::new(());
        let timer_stop = CancellationToken::new();
        *slot = Some(RetainedStatusSession {
            key,
            manager,
            startup_guard,
            max_age,
            idle_until,
            timer_id: Arc::clone(&timer_id),
            _timer_stop: timer_stop.clone().drop_guard(),
        });
        let slot = Arc::downgrade(&self.slot);
        tokio::spawn(async move {
            tokio::select! {
                () = timer_stop.cancelled() => return,
                () = tokio::time::sleep_until(idle_until) => {}
                () = request.connection_closed.cancelled() => {}
                _ = request.auth_changes.changed() => {}
            }
            let Some(slot) = slot.upgrade() else {
                return;
            };
            let mut slot = slot.lock().await;
            if slot.as_ref().is_some_and(|entry| Arc::ptr_eq(&entry.timer_id, &timer_id))
                && let Some(entry) = slot.take()
            {
                entry.manager.shutdown().await;
            }
        });
    }
}
