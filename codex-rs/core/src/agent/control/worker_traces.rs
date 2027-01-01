//! Reads what a loaded worker's own session still shows about its work.

use codex_agent_task_store::AttemptId;
use codex_protocol::ThreadId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_utils_path_uri::PathUri;

use super::AgentControl;

/// Observed by the host, not reported by the worker.
#[derive(Debug, Default)]
pub(crate) struct WorkerTraces {
    /// Native paths of the files this attempt read.
    pub(crate) files_read: Vec<String>,
    /// The last text the worker wrote.
    pub(crate) last_message: Option<String>,
}

impl AgentControl {
    /// Empty for a worker that is no longer loaded. Nothing is loaded for it.
    pub(crate) async fn worker_traces(&self, worker: ThreadId, attempt: AttemptId) -> WorkerTraces {
        let Ok(state) = self.upgrade() else { return WorkerTraces::default() };
        let Ok(thread) = state.get_thread(worker).await else { return WorkerTraces::default() };
        let history = thread.codex.session.clone_history().await;
        let files_read = history.tool_history_state_ref()
            .worker_source_ranges(&worker.to_string(), attempt)
            .unwrap_or_default()
            .into_keys()
            .filter_map(|uri| PathUri::parse(&uri).ok().map(|uri| uri.inferred_native_path_string()))
            .collect();
        let last_message = history.raw_items().iter().rev().find_map(|item| match item {
            ResponseItem::Message { role, content, .. } if role == "assistant" => {
                let text = content.iter().filter_map(|part| match part {
                    ContentItem::OutputText { text, .. } => Some(text.as_str()),
                    _ => None,
                }).collect::<String>();
                (!text.trim().is_empty()).then_some(text)
            }
            _ => None,
        });
        WorkerTraces { files_read, last_message }
    }
}
