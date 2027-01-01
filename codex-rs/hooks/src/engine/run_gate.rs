//! Owns which matching handlers may run, and the signal that one could change the workspace.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use super::ConfiguredHandler;

tokio::task_local! {
    static COMMAND_EFFECTS: Arc<AtomicBool>;
}

/// Observe actual command entry without changing persisted hook/wire outcomes.
pub async fn observe_command_effects<T>(
    entered: Arc<AtomicBool>,
    work: impl std::future::Future<Output = T>,
) -> T {
    COMMAND_EFFECTS.scope(entered, work).await
}

/// A handler was entered that is able to change the workspace, also if its result is lost.
pub(crate) fn mark_effects_possible() {
    let _ = COMMAND_EFFECTS.try_with(|entered| entered.store(true, Ordering::Release));
}

/// Preview and execution ask the same gate.
#[derive(Clone, Copy, Default)]
pub(crate) struct RunGate<'a> {
    terminal_mcp_servers: Option<&'a HashSet<String>>,
}

impl<'a> RunGate<'a> {
    /// For the end of a turn, which concerns only the servers that the turn called.
    pub(crate) fn terminal(mcp_servers: &'a HashSet<String>) -> Self {
        Self { terminal_mcp_servers: Some(mcp_servers) }
    }

    pub(crate) fn admits(&self, handler: &ConfiguredHandler) -> bool {
        handler.admitted()
            && self
                .terminal_mcp_servers
                .is_none_or(|servers| handler.applies_to_terminal_event(servers))
    }
}