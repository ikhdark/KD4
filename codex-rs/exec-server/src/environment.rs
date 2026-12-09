use std::sync::Arc;

use uuid::Uuid;

use crate::ExecServerError;
use crate::ExecServerRuntimePaths;
use crate::ExecutorFileSystem;
use crate::local_file_system::LocalFileSystem;
use crate::local_process::LocalProcess;
use crate::process::ExecBackend;

pub const LOCAL_ENVIRONMENT_ID: &str = "local";

/// Owns the process-local execution and filesystem capabilities.
#[derive(Debug)]
pub struct EnvironmentManager {
    environment: Arc<Environment>,
}

impl EnvironmentManager {
    pub fn local(runtime_paths: ExecServerRuntimePaths) -> Self {
        Self {
            environment: Arc::new(Environment {
                approval_scope_id: Uuid::new_v4().to_string(),
                exec_backend: Arc::new(LocalProcess::new()),
                filesystem: Arc::new(LocalFileSystem::unsandboxed()),
                runtime_paths,
            }),
        }
    }

    pub fn environment(&self) -> Arc<Environment> {
        Arc::clone(&self.environment)
    }
}

/// The local execution and filesystem owners for this runtime.
pub struct Environment {
    approval_scope_id: String,
    exec_backend: Arc<dyn ExecBackend>,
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

    /// Fresh advisory support from the local owners, never an admission decision.
    pub async fn capability_report(
        &self,
        query: crate::CapabilityQuery,
    ) -> Result<crate::CapabilityReport, ExecServerError> {
        query.validate().map_err(|error| ExecServerError::Protocol(error.into()))?;
        use crate::protocol::*;
        let methods = [
            EXEC_METHOD, EXEC_OWNED_METHOD, EXEC_READ_METHOD, EXEC_WRITE_METHOD,
            EXEC_CLOSE_STDIN_METHOD, EXEC_SIGNAL_METHOD, EXEC_TERMINATE_METHOD,
            CAPABILITY_MANIFEST_METHOD, LOOKUP_EXECUTABLE_METHOD,
            LOOKUP_EXECUTABLES_METHOD, FS_LOOKUP_BATCH_METHOD,
            FS_READ_FILE_METHOD, FS_READ_FILE_BOUNDED_METHOD, FS_READ_FILE_RANGE_METHOD,
            FS_CHECKSUM_FILE_METHOD, FS_WRITE_FILE_METHOD, FS_CREATE_DIRECTORY_METHOD,
            FS_GET_METADATA_METHOD, FS_CANONICALIZE_METHOD, FS_READ_DIRECTORY_METHOD,
            FS_WALK_METHOD, FS_REMOVE_METHOD, FS_COPY_METHOD, FS_MUTATE_FILE_IF_MATCHES_METHOD,
        ].into_iter().map(str::to_string).collect();
        let manifest = crate::capabilities::manifest(&self.runtime_paths, "codex-native", methods, false)?;
        Ok(crate::CapabilityReport::new(Some(manifest), query))
    }

    /// Opaque identity used to scope reusable approvals to this instance.
    pub fn approval_scope_id(&self) -> &str {
        &self.approval_scope_id
    }

    /// Coordination identity independent of permission and approval instances.
    pub fn coordination_resource_id(&self) -> String {
        LOCAL_ENVIRONMENT_ID.to_string()
    }


    pub fn get_exec_backend(&self) -> Arc<dyn ExecBackend> {
        Arc::clone(&self.exec_backend)
    }


    pub fn get_filesystem(&self) -> Arc<dyn ExecutorFileSystem> {
        Arc::clone(&self.filesystem)
    }
}
