use super::ContextualUserFragment;
use codex_protocol::config_types::MultiAgentMode;
use codex_protocol::protocol::MULTI_AGENT_MODE_CLOSE_TAG;
use codex_protocol::protocol::MULTI_AGENT_MODE_OPEN_TAG;

const SCOPE_BASED_ROOT_MODE_TEXT: &str = concat!(
    "Work solo by default. When you determine that a task is too large to cover and implement ",
    "reliably alone, you must delegate independent, bounded workstreams to the smallest team ",
    "that can cover them within available capacity and user limits. No separate request to ",
    "delegate is needed in that case. Assign implementation and permitted verification where ",
    "in scope, not just reconnaissance. Keep tightly coupled work local and retain ownership ",
    "of integration, complete coverage, and final verification. Reassess as scope grows or ",
    "gaps appear. Do not delegate against the user's instructions or exceed read-only scope ",
    "or applicable permissions. For other tasks, delegate only when the user or applicable ",
    "AGENTS.md or skill instructions explicitly authorize it. Requests for thoroughness alone ",
    "do not authorize delegation. Authorization is task-scoped: status updates, interruptions, ",
    "and continuations preserve it; after an individual worker finishes, resume it only for ",
    "corrections within its assignment while the task is active. Prior delegation and available ",
    "workers do not authorize a subsequent task."
);

const EXPLICIT_REQUEST_ONLY_MULTI_AGENT_MODE_TEXT: &str = concat!(
    "Default to root-only execution for each new user task. Do not delegate work, including ",
    "spawning sub-agents or assigning work to existing agents through followup_task, send_message ",
    "or other tools, unless the user or applicable AGENTS.md/skill instructions explicitly ",
    "authorize delegation for that task. Task-scoped authorization expires when the overall user ",
    "task is completed. Worker completion alone neither revokes that authorization nor authorizes ",
    "new work: the root may resume the worker for corrections within its original assignment while ",
    "the overall task remains active. Prior delegation and available workers do not authorize ",
    "delegating a subsequent task. Status updates, interruptions and continuations of an unfinished ",
    "task preserve its applicable authorization. Requests for thoroughness or investigation alone ",
    "do not authorize delegation."
);


#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffectiveMultiAgentMode {
    Custom(String),
    ExplicitRequestOnly,
    ScopeBasedRoot,
}

impl EffectiveMultiAgentMode {
    pub fn to_persisted_mode(&self) -> MultiAgentMode {
        match self {
            Self::Custom(hint_text) => MultiAgentMode::Custom(hint_text.clone()),
            Self::ExplicitRequestOnly => MultiAgentMode::ExplicitRequestOnly,
            // Bind the exact policy text to the snapshot without adding a wire
            // variant or treating old Proactive snapshots as the same policy.
            Self::ScopeBasedRoot => MultiAgentMode::Custom(SCOPE_BASED_ROOT_MODE_TEXT.to_owned()),
        }
    }

    pub fn needs_inactive_reset(previous: &MultiAgentMode) -> bool {
        // Custom includes user-configured policies and persisted built-in text
        // from any release. Neither should survive an inactive transition.
        matches!(previous, MultiAgentMode::Proactive | MultiAgentMode::Custom(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiAgentModeInstructions {
    multi_agent_mode: EffectiveMultiAgentMode,
}

impl MultiAgentModeInstructions {
    pub fn new(multi_agent_mode: EffectiveMultiAgentMode) -> Self {
        Self { multi_agent_mode }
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
        std::borrow::Cow::Borrowed(match &self.multi_agent_mode {
            EffectiveMultiAgentMode::Custom(hint_text) => hint_text,
            EffectiveMultiAgentMode::ExplicitRequestOnly => {
                EXPLICIT_REQUEST_ONLY_MULTI_AGENT_MODE_TEXT
            }
            EffectiveMultiAgentMode::ScopeBasedRoot => SCOPE_BASED_ROOT_MODE_TEXT,
        })
    }
}
