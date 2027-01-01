//! Owns what a wait call asks for, including the forms that earlier versions offered.

use codex_tools::builtin_specs::CompletionMode;
use serde::Deserialize;
use serde::de::IgnoredAny;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WaitArgs {
    targets: Option<Vec<String>>,
    completion_mode: Option<CompletionMode>,
    /// Threads from before an update still hold this form.
    continuation: Option<Continuation>,
    #[serde(rename = "mailbox_only")]
    _mailbox_only: Option<IgnoredAny>,
    #[serde(rename = "dependencies_only")]
    _dependencies_only: Option<IgnoredAny>,
    #[serde(rename = "dependency_cursor")]
    _dependency_cursor: Option<IgnoredAny>,
    /// A wait ends on events. A deadline only ended it with nothing.
    #[serde(rename = "timeout_ms")]
    _timeout_ms: Option<IgnoredAny>,
}

#[derive(Debug, Deserialize)]
struct Continuation {
    mode: Option<CompletionMode>,
    #[serde(default)]
    pending: Vec<ContinuedAttempt>,
}

#[derive(Debug, Deserialize)]
struct ContinuedAttempt {
    thread_id: String,
}

impl WaitArgs {
    /// The named workers. Empty means all that are open.
    pub(super) fn targets(&self) -> Vec<String> {
        let mut targets = self.targets.clone().unwrap_or_default();
        targets.extend(self.continuation.iter().flat_map(|resumed| &resumed.pending)
            .map(|attempt| attempt.thread_id.clone()));
        targets
    }

    pub(super) fn mode(&self) -> CompletionMode {
        self.completion_mode
            .or_else(|| self.continuation.as_ref()?.mode)
            .unwrap_or_default()
    }
}
