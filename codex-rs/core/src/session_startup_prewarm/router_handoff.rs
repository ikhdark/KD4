//! Owns the one-shot handoff of a prepared router to the first turn.

use std::sync::Arc;
use std::time::Duration;

use codex_protocol::dynamic_tools::DynamicToolSpec;

use crate::config::Config;
use crate::tools::router::ToolRouter;

/// Past the MCP snapshot deadline both router builds are subject to.
const FIRST_TURN_ROUTER_WAIT: Duration = Duration::from_secs(3);

pub(crate) struct PreparedStartupRouter {
    pub(crate) planning_generation: u64,
    pub(crate) config: Arc<Config>,
    pub(crate) dynamic_tools: Vec<DynamicToolSpec>,
    pub(crate) router: Arc<ToolRouter>,
}

enum StartupPreparedRouterState {
    Open(Option<PreparedStartupRouter>),
    Closed,
}

/// One-shot handoff from speculative startup preparation to the first real turn.
///
/// The first plan attempt closes the handoff even when startup lost the race, so
/// a late speculative result can never leak into a later turn.
pub(crate) struct StartupPreparedRouterCache {
    state: tokio::sync::Mutex<StartupPreparedRouterState>,
    building: Arc<tokio::sync::watch::Sender<bool>>,
}

impl Default for StartupPreparedRouterCache {
    fn default() -> Self {
        Self {
            state: tokio::sync::Mutex::new(StartupPreparedRouterState::Open(None)),
            building: Arc::new(tokio::sync::watch::channel(false).0),
        }
    }
}

/// Marks a speculative build as running, through every exit including abort.
pub(crate) struct StartupRouterBuild(Arc<tokio::sync::watch::Sender<bool>>);

impl Drop for StartupRouterBuild {
    fn drop(&mut self) {
        self.0.send_replace(false);
    }
}

impl StartupPreparedRouterCache {
    pub(crate) fn begin_build(&self) -> StartupRouterBuild {
        self.building.send_replace(true);
        StartupRouterBuild(Arc::clone(&self.building))
    }

    pub(crate) async fn publish(&self, prepared: PreparedStartupRouter) -> bool {
        let mut state = self.state.lock().await;
        if let StartupPreparedRouterState::Open(slot) = &mut *state {
            *slot = Some(prepared);
            true
        } else {
            false
        }
    }

    /// A speculative build started before this turn and costs the same as the turn's own, so
    /// a second build could only finish later while competing with it.
    pub(crate) async fn take_for_first_turn(&self) -> Option<PreparedStartupRouter> {
        let mut building = self.building.subscribe();
        let finished = building.wait_for(|building| !*building);
        let _ = tokio::time::timeout(FIRST_TURN_ROUTER_WAIT, finished).await;
        let mut state = self.state.lock().await;
        match std::mem::replace(&mut *state, StartupPreparedRouterState::Closed) {
            StartupPreparedRouterState::Open(prepared) => prepared,
            StartupPreparedRouterState::Closed => None,
        }
    }
}
