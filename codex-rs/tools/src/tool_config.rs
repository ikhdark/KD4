use codex_protocol::openai_models::ReasoningEffort;

pub const DEFAULT_SPAWN_AGENT_MODEL: &str = "gpt-6.3-astra";
pub const DEFAULT_SPAWN_AGENT_REASONING_EFFORT: ReasoningEffort = ReasoningEffort::Medium;

pub const DEFAULT_READ_ONLY_AGENT_MODEL: &str = "gpt-6.2-sol";
pub const DEFAULT_READ_ONLY_AGENT_REASONING_EFFORT: ReasoningEffort = ReasoningEffort::High;

