//! Owns the local execution environment a turn runs in.

use codex_utils_path_uri::PathUri;
use tokio_util::sync::CancellationToken;

use super::super::*;

pub(crate) struct TurnEnvironmentLifecycle {
    cancellation: CancellationToken,
}

impl TurnEnvironmentLifecycle {
    pub(crate) fn new() -> Self {
        Self {
            cancellation: CancellationToken::new(),
        }
    }

    pub(crate) fn cancellation_token(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    pub(crate) fn cancel(&self) {
        self.cancellation.cancel();
    }
}

impl Drop for TurnEnvironmentLifecycle {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Clone)]
pub(crate) struct TurnEnvironment {
    /// Local owner label in operation and output receipts, not a routing selector.
    pub(crate) environment_id: String,
    pub(crate) environment: Arc<Environment>,
    cwd: AbsolutePathBuf,
    cwd_uri: PathUri,
    pub(crate) shell: shell::Shell,
    _lifecycle: Arc<TurnEnvironmentLifecycle>,
}

impl TurnEnvironment {
    pub(crate) fn owner_id(&self) -> String {
        format!("{}:local", self.environment.approval_scope_id())
    }

    pub(crate) fn provenance(&self) -> codex_protocol::items::EnvironmentProvenance {
        codex_protocol::items::EnvironmentProvenance {
            environment_id: self.environment_id.clone(),
            owner_id: self.owner_id(),
        }
    }

    pub(crate) fn new(
        environment: Arc<Environment>,
        cwd: AbsolutePathBuf,
        shell: shell::Shell,
        lifecycle: Arc<TurnEnvironmentLifecycle>,
    ) -> Self {
        let cwd_uri = PathUri::from_abs_path(&cwd);
        Self {
            environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID.to_owned(),
            environment,
            cwd,
            cwd_uri,
            shell,
            _lifecycle: lifecycle,
        }
    }

    pub(crate) fn native_cwd(&self) -> &AbsolutePathBuf {
        &self.cwd
    }

    pub(crate) fn cwd(&self) -> &PathUri {
        &self.cwd_uri
    }
}

impl std::fmt::Debug for TurnEnvironment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnEnvironment")
            .field("environment", &self.environment)
            .field("cwd", &self.cwd)
            .field("shell", &self.shell)
            .finish_non_exhaustive()
    }
}
