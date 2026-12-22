use super::ContextualUserFragment;
use codex_protocol::agent_execution_guidance::POLICY;
use codex_protocol::protocol::MULTI_AGENT_MODE_CLOSE_TAG;
use codex_protocol::protocol::MULTI_AGENT_MODE_OPEN_TAG;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiAgentModeInstructions;

impl MultiAgentModeInstructions {
    pub(crate) fn is_current_text(text: &str) -> bool {
        text.strip_prefix(MULTI_AGENT_MODE_OPEN_TAG)
            .and_then(|body| body.strip_suffix(MULTI_AGENT_MODE_CLOSE_TAG))
            == Some(POLICY)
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
        std::borrow::Cow::Borrowed(POLICY)
    }
}
