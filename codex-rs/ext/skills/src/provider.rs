use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

mod executor;
mod host;

use codex_core_skills::HostSkillsSnapshot;
use codex_exec_server::FileSystemSandboxContext;
use codex_exec_server::LOCAL_ENVIRONMENT_ID;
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

#[derive(Clone, Debug)]
pub struct SkillListQuery {
    pub continuation: Option<crate::catalog::SkillDiscoveryContinuation>,
    pub turn_id: String,
    pub executor_roots: Vec<SelectedCapabilityRoot>,
    pub bound_executor_roots: Vec<codex_exec_server::ResolvedSelectedCapabilityRoot>,
    /// Current-turn filesystem permissions for discovery; local roots without them are refused.
    pub local_file_system_sandbox: Option<FileSystemSandboxContext>,
    pub host_snapshot: Option<Arc<HostSkillsSnapshot>>,
    pub include_host_skills: bool,
    pub include_bundled_skills: bool,
}

#[derive(Clone, Debug)]
pub struct SkillReadRequest {
    pub authority: SkillAuthority,
    pub package: SkillPackageId,
    pub resource: SkillResourceId,
    /// Current-turn filesystem permissions for reads; local resources without them are refused.
    pub local_file_system_sandbox: Option<FileSystemSandboxContext>,
    pub host_snapshot: Option<Arc<HostSkillsSnapshot>>,
    /// Only the leading bytes the caller can use. Host and executor providers
    /// then read at most that prefix instead of materializing the whole file;
    /// a longer resource yields its longest valid UTF-8 prefix. `None` reads in
    /// full.
    pub max_text_bytes: Option<usize>,
}

pub(crate) fn local_sandbox_for<'a>(
    sandbox: Option<&'a FileSystemSandboxContext>,
    environment_id: &str,
) -> Option<&'a FileSystemSandboxContext> {
    sandbox.filter(|_| environment_id == LOCAL_ENVIRONMENT_ID)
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
