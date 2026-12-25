use std::sync::Arc;

use uuid::Uuid;

use crate::ExecServerError;
use crate::ExecServerRuntimePaths;
use crate::ExecutorFileSystem;
use crate::local_file_system::LocalFileSystem;

pub const LOCAL_ENVIRONMENT_ID: &str = "local";

/// Owns the process-local filesystem and executable lookup.
#[derive(Debug)]
pub struct EnvironmentManager {
    environment: Arc<Environment>,
}

impl EnvironmentManager {
    pub fn local(runtime_paths: ExecServerRuntimePaths) -> Self {
        Self {
            environment: Arc::new(Environment {
                approval_scope_id: Uuid::new_v4().to_string(),
                filesystem: Arc::new(LocalFileSystem::unsandboxed()),
                runtime_paths,
            }),
        }
    }

    pub fn environment(&self) -> Arc<Environment> {
        Arc::clone(&self.environment)
    }
}

/// The local filesystem owner and runtime paths for this runtime.
pub struct Environment {
    approval_scope_id: String,
    filesystem: Arc<dyn ExecutorFileSystem>,
    runtime_paths: ExecServerRuntimePaths,
}

impl std::fmt::Debug for Environment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Environment").finish_non_exhaustive()
    }
}

impl Environment {
    /// Uses the local filesystem and process environment without launching anything.
    pub async fn lookup_executable(
        &self,
        params: crate::LookupExecutableParams,
    ) -> Result<crate::LookupExecutableResponse, ExecServerError> {
        crate::executable_lookup::lookup_executable(self.filesystem.as_ref(), &params)
            .await
            .map_err(|error| ExecServerError::Protocol(error.to_string()))
    }

    pub async fn lookup_executables(
        &self,
        params: crate::LookupExecutablesParams,
    ) -> Result<Vec<codex_file_system::FileSystemLookupResult>, ExecServerError> {
        crate::executable_lookup::lookup_executables(self.filesystem.as_ref(), &params)
            .await
            .map_err(|error| ExecServerError::Protocol(error.to_string()))
    }

    pub fn runtime_paths(&self) -> &ExecServerRuntimePaths {
        &self.runtime_paths
    }

    /// Opaque identity used to scope reusable approvals to this instance.
    pub fn approval_scope_id(&self) -> &str {
        &self.approval_scope_id
    }

    pub fn get_filesystem(&self) -> Arc<dyn ExecutorFileSystem> {
        Arc::clone(&self.filesystem)
    }
}
