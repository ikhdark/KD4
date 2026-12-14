use super::ContextualUserFragment;
use codex_protocol::protocol::MULTI_AGENT_MODE_CLOSE_TAG;
use codex_protocol::protocol::MULTI_AGENT_MODE_OPEN_TAG;

const ROOT_MODE_TEXT: &str = concat!(
    "Delegation decisions belong to the root. Workers stay within their assigned scope; ",
    "only the root can delegate. This policy grants no execution authority. ",
    "Task complexity alone neither requires nor rules out delegation. For discretionary work, ",
    "delegate only when matched qualification evidence covers the workload and shows a net ",
    "benefit to the delivered result across the whole execution tree. Otherwise work locally. ",
    "No specialization is currently qualified. Do not treat available capacity, a task name, ",
    "or a request for thoroughness as evidence. Use deterministic tools for mechanical work. ",
    "Honor explicit delegation or independent review requirements within their scope; ",
    "a requested qualification benchmark may exercise its specified candidate, not authorize ",
    "it for ordinary work. Never exceed user limits, read-only scope or applicable permissions. ",
    "Keep required reviews bounded and read-only. Use discretionary independent review only ",
    "for unresolved material uncertainty and under the same qualification rule. ",
    "Assign independent outcomes through permitted verification, not just reconnaissance. ",
    "Root owns integration, complete coverage, and final verification. ",
    "Authorization is task-scoped: status updates, interruptions, ",
    "and continuations preserve it; after an individual worker finishes, resume it only for ",
    "corrections within its assignment while the task is active. Prior delegation and available ",
    "workers do not authorize a subsequent task."
);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiAgentModeInstructions;

impl MultiAgentModeInstructions {
    pub(crate) fn is_current_text(text: &str) -> bool {
        text.strip_prefix(MULTI_AGENT_MODE_OPEN_TAG)
            .and_then(|body| body.strip_suffix(MULTI_AGENT_MODE_CLOSE_TAG))
            == Some(ROOT_MODE_TEXT)
    }
}

impl ContextualUserFragment for MultiAgentModeInstructions {
    fn role(&self) -> &'static str {
        "developer"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        (MULTI_AGENT_MODE_OPEN_TAG, MULTI_AGENT_MODE_CLOSE_TAG)
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(ROOT_MODE_TEXT)
    }
}
