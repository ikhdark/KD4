use std::sync::Arc;

use uuid::Uuid;

use crate::ExecutorFileSystem;
use crate::local_file_system::LocalFileSystem;

/// Owns the process-local filesystem.
#[derive(Debug)]
pub struct EnvironmentManager {
    environment: Arc<Environment>,
}

impl EnvironmentManager {
    pub fn local() -> Self {
        Self {
            environment: Arc::new(Environment {
                approval_scope_id: Uuid::new_v4().to_string(),
                filesystem: Arc::new(LocalFileSystem),
            }),
        }
    }

    pub fn environment(&self) -> Arc<Environment> {
        Arc::clone(&self.environment)
    }
}

/// The local filesystem owner for this runtime.
pub struct Environment {
    approval_scope_id: String,
    filesystem: Arc<dyn ExecutorFileSystem>,
}

impl std::fmt::Debug for Environment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Environment").finish_non_exhaustive()
    }
}

impl Environment {
    /// Opaque identity used to scope reusable approvals to this instance.
    pub fn approval_scope_id(&self) -> &str {
        &self.approval_scope_id
    }

    pub fn get_filesystem(&self) -> Arc<dyn ExecutorFileSystem> {
        Arc::clone(&self.filesystem)
    }
}
