use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

mod executor;
mod host;
mod orchestrator;

use codex_core_skills::HostSkillsSnapshot;
use codex_extension_api::EnvironmentFileSystemSandbox;
use codex_mcp::McpResourceClient;
use codex_protocol::capabilities::SelectedCapabilityRoot;

use crate::catalog::SkillAuthority;
use crate::catalog::SkillCatalog;
use crate::catalog::SkillPackageId;
use crate::catalog::SkillProviderError;
use crate::catalog::SkillProviderErrorKind;
use crate::catalog::SkillProviderResult;
use crate::catalog::SkillReadResult;
use crate::catalog::SkillResourceId;

pub use executor::ExecutorSkillProvider;
pub use host::HostSkillProvider;
pub(crate) use host::host_skill_metadata;
pub(crate) use orchestrator::OrchestratorResourcePage;
pub use orchestrator::OrchestratorSkillProvider;

#[derive(Clone, Debug)]
pub struct SkillListQuery {
    pub continuation: Option<crate::catalog::SkillDiscoveryContinuation>,
    pub turn_id: String,
    pub executor_roots: Vec<SelectedCapabilityRoot>,
    pub bound_executor_roots: Vec<codex_exec_server::ResolvedSelectedCapabilityRoot>,
    /// Current-turn filesystem permissions for executor discovery; roots without one are refused.
    pub executor_file_system_sandboxes: Vec<EnvironmentFileSystemSandbox>,
    pub host_snapshot: Option<Arc<HostSkillsSnapshot>>,
    pub include_host_skills: bool,
    pub include_bundled_skills: bool,
    pub include_orchestrator_skills: bool,
    pub mcp_resources: Option<Arc<McpResourceClient>>,
}

#[derive(Clone, Debug)]
pub struct SkillReadRequest {
    pub authority: SkillAuthority,
    pub package: SkillPackageId,
    pub resource: SkillResourceId,
    /// Current-turn filesystem permissions for executor reads; resources without one are refused.
    pub executor_file_system_sandboxes: Vec<EnvironmentFileSystemSandbox>,
    pub host_snapshot: Option<Arc<HostSkillsSnapshot>>,
    pub mcp_resources: Option<Arc<McpResourceClient>>,
    /// Only the leading bytes the caller can use. Host and executor providers
    /// then read at most that prefix instead of materializing the whole file;
    /// a longer resource yields its longest valid UTF-8 prefix. `None` reads in
    /// full. The orchestrator enforces its own resource limit and ignores this.
    pub max_text_bytes: Option<usize>,
}

pub type SkillProviderFuture<'a, T> =
    Pin<Box<dyn Future<Output = SkillProviderResult<T>> + Send + 'a>>;

/// Source-specific skill catalog and resource access.
///
/// Implementations must preserve authority boundaries: a resource listed by a
/// provider must be read through the same provider/authority rather
/// than converted into an ambient local path.
/// Reads must reject foreign authorities and return the exact requested resource identity.
/// Successful executor catalogs are stable for the same bound root and environment instance;
/// turn IDs and transient availability do not invalidate a successful snapshot.
/// Orchestrator catalogs and contents are stable within the MCP client cache generation.
pub trait SkillProvider: Send + Sync {
    fn list(&self, query: SkillListQuery) -> SkillProviderFuture<'_, SkillCatalog>;

    fn list_shared(&self, query: SkillListQuery) -> SkillProviderFuture<'_, Arc<SkillCatalog>> {
        Box::pin(async move { self.list(query).await.map(Arc::new) })
    }

    /// Observe discovery within one absolute deadline. Providers with resumable discovery
    /// should settle and return their accumulated catalog and continuation at the cutoff.
    fn list_shared_until(
        &self,
        query: SkillListQuery,
        deadline: tokio::time::Instant,
    ) -> SkillProviderFuture<'_, Arc<SkillCatalog>> {
        Box::pin(async move {
            tokio::time::timeout_at(deadline, self.list_shared(query))
                .await
                .unwrap_or_else(|_| {
                    Err(SkillProviderError::new(
                        "Skill discovery timed out; retry discovery to try again.",
                    )
                    .with_kind(SkillProviderErrorKind::Timeout))
                })
        })
    }

    fn read(&self, request: SkillReadRequest) -> SkillProviderFuture<'_, SkillReadResult>;
}
