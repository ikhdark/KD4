//! Runtime support for Model Context Protocol (MCP) servers.
//!
//! This module contains data that describes the runtime environment in which MCP
//! servers execute, plus the sandbox state payload sent to capable servers and a
//! tiny shared metrics helper. Transport startup and orchestration live in
//! [`crate::rmcp_client`] and [`crate::connection_manager`].

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use codex_exec_server::Environment;
use codex_exec_server::EnvironmentManager;
use codex_protocol::models::PermissionProfile;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SandboxState {
    pub permission_profile: PermissionProfile,
    pub sandbox_cwd: PathUri,
}

/// Runtime context for host-local MCP stdio.
///
/// The canonical owner starts and supervises each child. A server that omits
/// its working directory inherits the session's local fallback cwd.
#[derive(Clone)]
pub struct McpRuntimeContext {
    environment: Option<Arc<Environment>>,
    local_stdio_fallback_cwd: PathBuf,
    defer_optional_stdio_startup: bool,
}

impl McpRuntimeContext {
    pub fn new(
        environment_manager: Arc<EnvironmentManager>,
        local_stdio_fallback_cwd: PathBuf,
    ) -> Self {
        Self {
            environment: Some(environment_manager.environment()),
            local_stdio_fallback_cwd,
            defer_optional_stdio_startup: false,
        }
    }

    pub(crate) fn uninitialized() -> Self {
        Self {
            environment: None,
            local_stdio_fallback_cwd: PathBuf::new(),
            defer_optional_stdio_startup: false,
        }
    }

    /// Optional local stdio servers whose identical catalog is already known in
    /// this process start on first use instead of at session creation.
    pub fn with_deferred_optional_stdio_startup(mut self, defer: bool) -> Self {
        self.defer_optional_stdio_startup = defer;
        self
    }

    pub fn defers_optional_stdio_startup(&self) -> bool {
        self.defer_optional_stdio_startup
    }

    pub fn local_fallback_cwd(&self) -> PathBuf {
        self.local_stdio_fallback_cwd.clone()
    }

    pub fn selected_scope_matches(&self, other: &Self) -> bool {
        self.local_stdio_fallback_cwd == other.local_stdio_fallback_cwd
            && self.is_compatible_with(other)
    }

    pub fn server_scope_matches(
        &self,
        other: &Self,
        config: &codex_config::McpServerConfig,
    ) -> bool {
        (config.cwd.is_some() || self.local_stdio_fallback_cwd == other.local_stdio_fallback_cwd)
            && self.is_compatible_with(other)
    }

    pub(crate) fn is_compatible_with(&self, other: &Self) -> bool {
        self.environment
            .as_ref()
            .zip(other.environment.as_ref())
            .is_some_and(|(left, right)| Arc::ptr_eq(left, right))
    }

    pub(crate) fn local_stdio_environment(&self) -> Option<&Environment> {
        self.environment.as_deref()
    }
}

pub(crate) fn emit_duration(metric: &str, duration: Duration, tags: &[(&str, &str)]) {
    if let Some(metrics) = codex_otel::global() {
        let _ = metrics.record_duration(metric, duration, tags);
    }
}

