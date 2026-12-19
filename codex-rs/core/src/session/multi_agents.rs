use crate::config::MultiAgentV2Config;
use crate::context::MultiAgentModeInstructions;
use crate::session::turn_context::TurnContext;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use std::borrow::Cow;

/// Host-owned `read_file` locator for the configured delegation guidance.
pub(crate) use codex_conversation::MULTI_AGENT_USAGE_HINT_LOCATOR as USAGE_HINT_LOCATOR;

/// Defer assignment mechanics for the built-in root policy. The mode fragment
/// itself is eager so root can make the delegation decision before reading the guide.
const DEFERRED_ROOT_USAGE_HINT_TEXT: &str = "You are `/root`, the primary agent in a team of agents collaborating to fulfill the user's goals. When delegation is authorized, use `agent_control/spawn` for new assignments and `followup_task` for eligible continuations. Use the advertised namespace and entrypoints. Before spawning, messaging or waiting on agents, read the team guidance with `read_file(path=\"context:multi-agent\")`.";

pub(super) fn usage_hint_text<'a>(
    turn_context: &'a TurnContext,
    session_source: &SessionSource,
) -> Option<Cow<'a, str>> {
    let config = &turn_context.config.multi_agent_v2;
    let text = configured_usage_hint_text_for_source(config, session_source)?;
    let root = !matches!(session_source, SessionSource::SubAgent(_));
    if root {
        return Some(Cow::Borrowed(DEFERRED_ROOT_USAGE_HINT_TEXT));
    }
    Some(Cow::Owned(render_usage_hint(text, config)))
}

/// The configured guidance, deferred or not, that the locator serves.
pub(crate) fn full_usage_hint_text(
    turn_context: &TurnContext,
    session_source: &SessionSource,
) -> Option<String> {
    let config = &turn_context.config.multi_agent_v2;
    let text = configured_usage_hint_text_for_source(config, session_source)?;
    Some(render_usage_hint(text, config))
}

fn render_usage_hint(text: &str, config: &MultiAgentV2Config) -> String {
    let slots = config.max_concurrent_threads_per_session;
    let effective = config.child_capacity() + 1;
    if effective < slots {
        return format!("{text}\nThe configured limit is {slots}; the runtime supports {effective} concurrent executions including the root, not a count of free slots or a workload budget.");
    }
    format!("{text}\nThe configured limit is {slots} concurrent executions including the root, not a count of free slots or a workload budget.")
}

fn configured_usage_hint_text_for_source<'a>(
    multi_agent_v2: &'a MultiAgentV2Config,
    session_source: &SessionSource,
) -> Option<&'a str> {
    match session_source {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. }) => {
            multi_agent_v2.subagent_usage_hint_text.as_deref()
        }
        SessionSource::Cli
        | SessionSource::VSCode
        | SessionSource::Exec
        | SessionSource::Mcp
        | SessionSource::Custom(_)
        | SessionSource::Unknown => multi_agent_v2.root_agent_usage_hint_text.as_deref(),
        SessionSource::SubAgent(_) => None,
    }
}


pub(super) fn policy_instructions(
    session_source: &SessionSource,
) -> Option<MultiAgentModeInstructions> {
    match session_source {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
        | SessionSource::Cli
        | SessionSource::VSCode
        | SessionSource::Exec
        | SessionSource::Mcp
        | SessionSource::Custom(_)
        | SessionSource::Unknown => Some(MultiAgentModeInstructions),
        SessionSource::SubAgent(_) => None,
    }
}
