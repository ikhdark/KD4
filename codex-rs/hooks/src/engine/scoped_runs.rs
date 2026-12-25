//! Admission and effect tracking for scoped hook runs.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::PoisonError;

use codex_config::HookRunScope;
use codex_protocol::ThreadId;

use super::ConfiguredHandler;

tokio::task_local! {
    static COMMAND_EFFECTS: std::sync::Arc<std::sync::atomic::AtomicBool>;
}

/// Observe actual command entry without changing persisted hook/wire outcomes.
pub async fn observe_command_effects<T>(
    entered: std::sync::Arc<std::sync::atomic::AtomicBool>,
    work: impl std::future::Future<Output = T>,
) -> T {
    COMMAND_EFFECTS.scope(entered, work).await
}

/// A handler's `once_per` scope plus its persisted hook key.
///
/// Run ids shift when handlers are inserted or reordered; the content-based key
/// does not, so recorded runs stay attached to the same handler across rebuilds.
#[derive(Debug, Clone)]
pub(crate) struct OncePerLimit {
    pub scope: HookRunScope,
    pub key: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum RunScope {
    Turn(ThreadId, String),
    Session(ThreadId),
}

pub(crate) type ScopedRuns = Mutex<HashMap<RunScope, HashSet<String>>>;

/// Tracks whether this invocation was entered, including launches whose
/// result is no longer known to the caller. An entered run keeps its claim.
#[derive(Default)]
pub(crate) struct HookExecution(std::sync::atomic::AtomicBool);

impl HookExecution {
    pub(crate) fn mark_entered(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Entered, and able to change the workspace.
    pub(crate) fn mark_effects_possible(&self) {
        self.mark_entered();
        let _ = COMMAND_EFFECTS
            .try_with(|entered| entered.store(true, std::sync::atomic::Ordering::Release));
    }
}

/// Owns an atomic claim through serialization, execution and cancellation.
pub(crate) struct ClaimedHandler<'a> {
    pub(crate) handler: &'a ConfiguredHandler,
    pub(crate) execution: HookExecution,
    claim: Option<(&'a ScopedRuns, RunScope, &'a str)>,
}

impl Drop for ClaimedHandler<'_> {
    fn drop(&mut self) {
        if *self.execution.0.get_mut() {
            return;
        }
        if let Some((runs, scope, key)) = self.claim.take() {
            let mut runs = runs.lock().unwrap_or_else(PoisonError::into_inner);
            if let std::collections::hash_map::Entry::Occupied(mut entry) = runs.entry(scope) {
                entry.get_mut().remove(key);
                if entry.get().is_empty() {
                    entry.remove_entry();
                }
            }
        }
    }
}

/// Preview only checks admission. Execution claims a handler under the same
/// lock, so concurrent calls cannot both enter the same once-per scope.
pub(crate) struct ScopedRunGate<'a> {
    once_per: &'a HashMap<String, OncePerLimit>,
    scoped_runs: &'a ScopedRuns,
    terminal_mcp_servers: Option<&'a HashSet<String>>,
    session_id: ThreadId,
    turn_id: String,
}

impl<'a> ScopedRunGate<'a> {
    pub(crate) fn new(
        once_per: &'a HashMap<String, OncePerLimit>,
        scoped_runs: &'a ScopedRuns,
        session_id: ThreadId,
        turn_id: &str,
    ) -> Self {
        Self {
            once_per,
            scoped_runs,
            terminal_mcp_servers: None,
            session_id,
            turn_id: turn_id.to_owned(),
        }
    }

    pub(super) fn with_terminal_mcp_servers(mut self, servers: &'a HashSet<String>) -> Self {
        self.terminal_mcp_servers = Some(servers);
        self
    }

    fn applies(&self, handler: &ConfiguredHandler) -> bool {
        handler.admitted() && self.terminal_mcp_servers
            .is_none_or(|servers| handler.applies_to_terminal_event(servers))
    }

    fn scope_key(&self, handler: &ConfiguredHandler) -> Option<(RunScope, &'a str)> {
        if self.once_per.is_empty() {
            return None;
        }
        let limit = self.once_per.get(&handler.run_id())?;
        let scope = match limit.scope {
            HookRunScope::Turn => RunScope::Turn(self.session_id, self.turn_id.clone()),
            HookRunScope::Session => RunScope::Session(self.session_id),
        };
        Some((scope, &limit.key))
    }

    pub(crate) fn admits(&self, handler: &ConfiguredHandler) -> bool {
        self.applies(handler)
            && self.scope_key(handler).is_none_or(|(scope, key)| {
                !self.scoped_runs
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&scope)
                    .is_some_and(|keys| keys.contains(key))
            })
    }

    pub(crate) fn claim<'b>(&'b self, handler: &'b ConfiguredHandler) -> Option<ClaimedHandler<'b>> {
        if !self.applies(handler) {
            return None;
        }
        let claim = if let Some((scope, key)) = self.scope_key(handler) {
            let mut runs = self.scoped_runs.lock().unwrap_or_else(PoisonError::into_inner);
            let keys = runs.entry(scope.clone()).or_default();
            if !keys.insert(key.to_owned()) {
                return None;
            }
            Some((self.scoped_runs, scope, key))
        } else {
            None
        };
        Some(ClaimedHandler {
            handler,
            execution: HookExecution::default(),
            claim,
        })
    }
}
