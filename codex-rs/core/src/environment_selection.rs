use std::fmt;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;

use codex_async_utils::CurrentValue;
use codex_exec_server::EnvironmentManager;
use codex_shell_command::powershell::script_with_native_exit_code;
use codex_shell_command::powershell::script_with_utf8_output;
use codex_utils_absolute_path::AbsolutePathBuf;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::future::Shared;
use tokio_util::task::TaskTracker;

use crate::session::turn_context::TurnEnvironment;
use crate::session::turn_context::TurnEnvironmentLifecycle;
use crate::shell::LocalShell;

/// Why the local environment is not ready, for everyone who waits for it.
#[derive(Clone, Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct EnvironmentStartupError(Arc<str>);

type TurnEnvironmentResult = Result<TurnEnvironment, EnvironmentStartupError>;
type TurnEnvironmentResolution = Shared<BoxFuture<'static, TurnEnvironmentResult>>;

/// A cwd and its startup lease. Copies keep the original startup alive; only
/// the session that created the lease cancels and drains it on shutdown.
#[derive(Clone)]
pub(crate) struct StartingTurnEnvironment {
    pub(crate) cwd: AbsolutePathBuf,
    resolution: TurnEnvironmentResolution,
    _lifecycle: Arc<TurnEnvironmentLifecycle>,
}

impl fmt::Debug for StartingTurnEnvironment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StartingTurnEnvironment")
            .field("cwd", &self.cwd)
            .field("resolved", &self.resolution.peek().is_some())
            .finish_non_exhaustive()
    }
}

impl StartingTurnEnvironment {
    pub(crate) fn has_failed(&self) -> bool {
        self.resolution.peek().is_some_and(Result::is_err)
    }

    pub(crate) async fn wait_until_ready(&self) -> TurnEnvironmentResult {
        let _readiness = crate::tools::tool_dispatch_trace::active_tool_dispatch_timing()
            .and_then(|timing| timing.turn_timing_state())
            .map(|timing| {
                timing.begin_local_phase(crate::turn_timing::TurnLocalPhase::ExecutorReadinessWait)
            });
        self.resolution.clone().await
    }
}

#[derive(Clone)]
struct LocalEnvironmentState {
    generation: u64,
    workspace: Option<StartingTurnEnvironment>,
}

pub(crate) struct ThreadEnvironments {
    environment_manager: Arc<EnvironmentManager>,
    local_shell: LocalShell,
    state: CurrentValue<Arc<LocalEnvironmentState>>,
    update_lock: Mutex<()>,
    shutdown: std::sync::atomic::AtomicBool,
    owned_lifecycles: Mutex<Vec<Weak<TurnEnvironmentLifecycle>>>,
    resolution_tasks: TaskTracker,
}

impl ThreadEnvironments {
    pub(crate) fn new(
        environment_manager: Arc<EnvironmentManager>,
        current: TurnEnvironmentSnapshot,
    ) -> Self {
        let workspace = match current.workspace {
            Some(SnapshotWorkspace::Current(workspace) | SnapshotWorkspace::Starting(workspace)) => {
                Some(workspace)
            }
            None => None,
        };
        Self {
            environment_manager,
            local_shell: LocalShell::default(),
            state: CurrentValue::new(Arc::new(LocalEnvironmentState {
                generation: current.generation,
                workspace,
            })),
            owned_lifecycles: Mutex::new(Vec::new()),
            resolution_tasks: TaskTracker::new(),
            update_lock: Mutex::new(()),
            shutdown: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Retain the exact workspace and startup result (including failure)
    /// when the cwd is unchanged. An inherited session must not replace it
    /// with a new resolution against a different owner.
    pub(crate) fn update_cwd(&self, cwd: &AbsolutePathBuf) -> bool {
        let _guard = self
            .update_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.shutdown.load(std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        let previous = self.state.load();
        if previous
            .workspace
            .as_ref()
            .is_some_and(|workspace| workspace.cwd == *cwd)
        {
            return false;
        }
        let lifecycle = Arc::new(TurnEnvironmentLifecycle::new());
        {
            let mut lifecycles = self
                .owned_lifecycles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let capacity = lifecycles.capacity();
            if lifecycles.len() == capacity {
                lifecycles.retain(|lifecycle| lifecycle.strong_count() != 0);
                if lifecycles.len() > capacity / 2 {
                    lifecycles.reserve(capacity);
                }
            }
            lifecycles.push(Arc::downgrade(&lifecycle));
        }
        let weak_lifecycle = Arc::downgrade(&lifecycle);
        let cancellation = lifecycle.cancellation_token();
        let environment = self.environment_manager.environment();
        let local_shell = self.local_shell.clone();
        let resolution_tasks = self.resolution_tasks.clone();
        let resolved_cwd = cwd.clone();
        let resolution = async move {
            let shell = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Err(cancelled_environment_resolution()),
                shell = local_shell.resolve(&resolution_tasks) => shell,
            }
            .map_err(|error| EnvironmentStartupError(error.to_string().into()))?;
            let lifecycle = weak_lifecycle
                .upgrade()
                .ok_or_else(cancelled_environment_resolution)?;
            Ok(TurnEnvironment::new(
                environment,
                resolved_cwd,
                shell.as_ref().clone(),
                lifecycle,
            ))
        }
        .boxed()
        .shared();
        if resolution.clone().now_or_never().is_none() {
            let pending = resolution.clone();
            drop(self.resolution_tasks.spawn(async move {
                drop(pending.await);
            }));
        }
        self.state.store(Arc::new(LocalEnvironmentState {
            generation: previous.generation.saturating_add(1),
            workspace: Some(StartingTurnEnvironment {
                cwd: cwd.clone(),
                resolution,
                _lifecycle: lifecycle,
            }),
        }));
        true
    }

    /// The workspace for one request. Its tools and instructions rely on a single answer, so a
    /// workspace that is still starting stays so for the whole request.
    pub(crate) async fn snapshot(&self) -> TurnEnvironmentSnapshot {
        let current = self.state.load();
        let workspace = current.workspace.as_ref().map(|workspace| {
            if matches!(workspace.resolution.peek(), Some(Ok(_))) {
                SnapshotWorkspace::Current(workspace.clone())
            } else {
                // A failed startup keeps its error and the exact cwd. It is
                // not permission to operate in a different workspace.
                SnapshotWorkspace::Starting(workspace.clone())
            }
        });
        TurnEnvironmentSnapshot {
            generation: current.generation,
            workspace,
        }
    }

    /// The workspace for a whole turn, which outlives a startup that it began during.
    pub(crate) fn snapshot_for_turn(&self) -> TurnEnvironmentSnapshot {
        let current = self.state.load();
        TurnEnvironmentSnapshot {
            generation: current.generation,
            workspace: current.workspace.clone().map(SnapshotWorkspace::Current),
        }
    }

    pub(crate) fn environment_manager(&self) -> Arc<EnvironmentManager> {
        Arc::clone(&self.environment_manager)
    }

    pub(crate) async fn snapshot_for_startup(
        &self,
        timing: Arc<crate::startup_timing::StartupTimingState>,
    ) -> TurnEnvironmentSnapshot {
        use crate::startup_timing::ExecutorStatus;
        let _guard = timing.begin_phase(crate::startup_timing::StartupPhase::ExecutorReadiness);
        timing.record_executor_status(ExecutorStatus::Pending);
        let snapshot = self.snapshot().await;
        timing.record_executor_status(match snapshot.workspace.as_ref() {
            Some(SnapshotWorkspace::Starting(workspace)) if workspace.has_failed() => ExecutorStatus::Failed,
            Some(SnapshotWorkspace::Starting(_)) => ExecutorStatus::Deferred,
            Some(SnapshotWorkspace::Current(_)) => ExecutorStatus::Ready,
            None => ExecutorStatus::NotStarted,
        });
        snapshot
    }

    pub(crate) fn shutdown(&self) {
        let _guard = self
            .update_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.shutdown
            .store(true, std::sync::atomic::Ordering::Release);
        let mut lifecycles = self
            .owned_lifecycles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        lifecycles.retain(|lifecycle| {
            if let Some(lifecycle) = lifecycle.upgrade() {
                lifecycle.cancel();
                true
            } else {
                false
            }
        });
    }

    /// Release the session's workspace and drain only the resolutions it owns.
    pub(crate) async fn finish_shutdown(&self) {
        let generation = self.state.load().generation;
        self.state.store(Arc::new(LocalEnvironmentState {
            generation,
            workspace: None,
        }));
        self.resolution_tasks.close();
        self.resolution_tasks.wait().await;
    }
}

/// Hooks outlive any one cwd, so they use the session's lookup rather than a
/// workspace that a later cwd change can cancel.
impl codex_hooks::HookShell for ThreadEnvironments {
    fn command_line<'a>(&'a self, script: &'a str) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
        async move {
            let shell = self.local_shell.resolve(&self.resolution_tasks).await?;
            shell.derive_exec_args(
                &script_with_utf8_output(&script_with_native_exit_code(script)),
                /*use_login_shell*/ false,
            )
        }
        .boxed()
    }
}

fn cancelled_environment_resolution() -> EnvironmentStartupError {
    EnvironmentStartupError("turn environment resolution was cancelled".into())
}

#[derive(Clone, Debug)]
enum SnapshotWorkspace {
    /// As ready as its startup is when asked.
    Current(StartingTurnEnvironment),
    /// Held at starting, also after its startup has completed.
    Starting(StartingTurnEnvironment),
}

#[derive(Clone, Debug, Default)]
pub(crate) struct TurnEnvironmentSnapshot {
    pub(crate) generation: u64,
    workspace: Option<SnapshotWorkspace>,
}

impl TurnEnvironmentSnapshot {
    pub(crate) fn primary(&self) -> Option<&TurnEnvironment> {
        match self.workspace.as_ref()? {
            SnapshotWorkspace::Current(workspace) => workspace.resolution.peek()?.as_ref().ok(),
            SnapshotWorkspace::Starting(_) => None,
        }
    }

    pub(crate) fn starting(&self) -> Option<&StartingTurnEnvironment> {
        match self.workspace.as_ref()? {
            SnapshotWorkspace::Current(workspace) => {
                (!matches!(workspace.resolution.peek(), Some(Ok(_)))).then_some(workspace)
            }
            SnapshotWorkspace::Starting(workspace) => Some(workspace),
        }
    }

    pub(crate) fn cwd(&self) -> Option<&AbsolutePathBuf> {
        match self.workspace.as_ref()? {
            SnapshotWorkspace::Current(workspace) | SnapshotWorkspace::Starting(workspace) => {
                Some(&workspace.cwd)
            }
        }
    }
}
