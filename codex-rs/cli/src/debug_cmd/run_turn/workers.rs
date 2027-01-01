//! Answers worker threads, each from the replies that the script gives its task name.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::VecDeque;

use codex_core::ScriptedReply;
use codex_core::ThreadManager;
use codex_protocol::ThreadId;
use serde_json::Value;
use serde_json::json;

use super::document::Observed;
use super::document::RequestKind;
use super::normalize::Normalizer;
use super::scripted::compaction_reply;
use super::scripted::is_compaction;
use super::source::ModelStep;

const NO_WORKER_SCRIPT: &str = "the offline run has no replies for this worker";
const WORKER_SCRIPT_EXHAUSTED: &str = "the script has no further reply for this worker";

pub(super) struct WorkerScripts {
    scripts: BTreeMap<String, VecDeque<ModelStep>>,
    /// Task names already looked up. A thread keeps its name.
    names: HashMap<ThreadId, String>,
    observed: BTreeMap<String, Observed>,
    refused: usize,
}

impl WorkerScripts {
    pub(super) fn new(scripts: BTreeMap<String, VecDeque<ModelStep>>) -> Self {
        Self { scripts, names: HashMap::new(), observed: BTreeMap::new(), refused: 0 }
    }

    /// The next step of this worker, or the reply that ends its turn.
    pub(super) async fn next(
        &mut self,
        manager: &ThreadManager,
        normalizer: &Normalizer,
        thread_id: ThreadId,
        body: &Value,
    ) -> Result<ModelStep, ScriptedReply> {
        let name = self.task_name(manager, thread_id).await;
        let Some(name) = name.filter(|name| self.scripts.contains_key(name)) else {
            return Err(self.refuse(NO_WORKER_SCRIPT));
        };
        let observed = self
            .observed
            .entry(name.clone())
            .or_insert_with(|| Observed::new(normalizer.separate()));
        if is_compaction(body) {
            observed.request(RequestKind::Compaction, body);
            return Err(compaction_reply(observed.sampling_requests(), body));
        }
        observed.request(RequestKind::Sampling, body);
        match self.scripts.get_mut(&name).and_then(VecDeque::pop_front) {
            Some(step) => Ok(step),
            None => Err(self.refuse(WORKER_SCRIPT_EXHAUSTED)),
        }
    }

    async fn task_name(&mut self, manager: &ThreadManager, thread_id: ThreadId) -> Option<String> {
        if let Some(name) = self.names.get(&thread_id) {
            return Some(name.clone());
        }
        let thread = manager.get_thread(thread_id).await.ok()?;
        let path = thread.config_snapshot().await.session_source.get_agent_path()?.to_string();
        let name = path.rsplit('/').next()?.to_string();
        self.names.insert(thread_id, name.clone());
        Some(name)
    }

    fn refuse(&mut self, message: &str) -> ScriptedReply {
        self.refused += 1;
        ScriptedReply::Refused { message: message.to_string() }
    }

    /// What each worker was sent, and how many requests had no reply.
    pub(super) fn into_document(mut self) -> (Value, usize) {
        let workers = std::mem::take(&mut self.observed)
            .into_iter()
            .map(|(name, observed)| {
                let unused = self.scripts.get(&name).map_or(0, VecDeque::len);
                let mut requests = observed.into_requests();
                requests["replies_unused"] = json!(unused);
                (name, requests)
            })
            .collect::<serde_json::Map<_, _>>();
        (Value::Object(workers), self.refused)
    }
}
