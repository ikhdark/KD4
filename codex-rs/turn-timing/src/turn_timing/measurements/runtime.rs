//! Runtime observation binding, causal links and tool-result evidence.

use serde_json::{Value, json};

use super::TurnTimingState;

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum JournalStatus {
    Expected,
    Unavailable,
}

impl JournalStatus {
    fn prepared(ready: bool) -> Self {
        if ready { Self::Expected } else { Self::Unavailable }
    }
}

impl TurnTimingState {
    pub fn observe_runtime(&self, kind: &str, operation: &str, data: Value) {
        if !codex_protocol::timing::observations::enabled() { return; }
        if let Some(scope) = self.observation_scope.get() {
            let _ = codex_protocol::timing::observations::record(kind, "", scope, operation, data);
        }
    }

    fn bound_runtime_observation_scope(&self) -> Option<&str> {
        if self.runtime_observation_bound.load(std::sync::atomic::Ordering::Acquire) {
            self.observation_scope.get().map(String::as_str)
        } else {
            None
        }
    }

    pub fn runtime_async_observations_enabled(&self) -> bool {
        self.bound_runtime_observation_scope().is_some()
            && codex_protocol::timing::observations::runtime_async_enabled()
    }

    pub fn observe_runtime_queued(&self, kind: &str, operation: &str, data: Value) {
        if let Some(scope) = self.bound_runtime_observation_scope() {
            let _ = codex_protocol::timing::observations::enqueue_runtime(
                kind, "", scope, operation, data,
            );
        }
    }

    /// Use the existing scope identity without waiting for a timing-state owner.
    /// Terminal publication and its timeout never enter the synchronous journal.
    pub fn observe_core_terminal(
        &self,
        turn: &str,
        outcome: codex_protocol::timing::observations::CoreTerminalOutcome,
        persist: bool,
    ) {
        if let Some(scope) = self.observation_scope.get() {
            codex_protocol::timing::observations::record_core_terminal(scope, turn, outcome, persist);
        }
    }

    pub fn observe_agent_joined(
        &self,
        operation: &str,
        join: codex_protocol::timing::observations::AgentJoinObservation,
    ) {
        if let Some(scope) = self.observation_scope.get() {
            codex_protocol::timing::observations::record_agent_joined(scope, operation, join);
        }
    }

    pub fn bind_runtime_observations(&self, thread: &str, turn: &str) {
        if !codex_protocol::timing::observations::enabled() { return; }
        let state = self.state();
        let scope = self.observation_scope.get();
        let origin = state.started_sample.map(|sample| sample.time.monotonic_ns);
        drop(state);
        let terminal_journal = JournalStatus::prepared(codex_protocol::timing::observations::prepare_terminal_lane());
        let runtime_async_journal =
            JournalStatus::prepared(codex_protocol::timing::observations::prepare_runtime_async_lane());
        let _ = codex_protocol::timing::observations::record(
            "scope_bound", thread, turn, scope.map_or("", String::as_str),
            json!({"origin_ns":origin, "terminal_journal":terminal_journal,
                "runtime_async_journal":runtime_async_journal}));
        if scope.is_some() {
            self.runtime_observation_bound.store(true, std::sync::atomic::Ordering::Release);
        }
    }

}
