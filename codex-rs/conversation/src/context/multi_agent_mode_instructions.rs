use super::ContextualUserFragment;
use codex_protocol::protocol::MULTI_AGENT_MODE_CLOSE_TAG;
use codex_protocol::protocol::MULTI_AGENT_MODE_OPEN_TAG;

const SCOPE_BASED_ROOT_MODE_TEXT: &str = concat!(
    "Delegation decisions belong to the root. Workers stay within their assigned scope and ",
    "bring any need for further delegation to the root. This policy grants no execution authority. ",
    "Work solo by default. When you determine that a task is too large to cover and implement ",
    "reliably alone, you must delegate independent, bounded workstreams to the smallest team ",
    "that can cover them within available capacity and user limits. No separate request to ",
    "delegate is needed in that case. Assign implementation and permitted verification where ",
    "in scope, not just reconnaissance. Keep tightly coupled work local and retain ownership ",
    "of integration, complete coverage, and final verification. Reassess as scope grows or ",
    "gaps appear. Do not delegate against the user's instructions or exceed read-only scope ",
    "or applicable permissions. When the task requires review or an independent review can ",
    "resolve material uncertainty that existing evidence cannot settle, the root must initiate ",
    "a bounded, read-only review through the advertised agent tools, if available. Do not wait ",
    "for the user to invoke review. This does not authorize broader delegation. Outside these ",
    "cases, delegate only when the user or applicable AGENTS.md or skill instructions explicitly ",
    "authorize it. Requests for thoroughness alone do not authorize delegation. ",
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
            == Some(SCOPE_BASED_ROOT_MODE_TEXT)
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
        std::borrow::Cow::Borrowed(SCOPE_BASED_ROOT_MODE_TEXT)
    }
}
