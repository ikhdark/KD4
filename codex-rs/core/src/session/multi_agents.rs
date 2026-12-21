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
const DEFERRED_ROOT_USAGE_HINT_TEXT: &str = concat!(
    "You are `/root`, the primary agent in a team of agents collaborating to fulfill the user's goals. ",
    "When delegation is authorized, use `agent_control/spawn` for new assignments and `followup_task` for eligible continuations. ",
    "Use the advertised namespace and entrypoints. ",
    "Before spawning, messaging or waiting on agents, read the team guidance with `read_file(path=\"context:multi-agent\")`.",
);

pub(super) fn usage_hint_text<'a>(
    turn_context: &'a TurnContext,
    session_source: &SessionSource,
) -> Option<Cow<'a, str>> {
    let config = &turn_context.config.multi_agent_v2;
    let audience = guidance_audience(session_source)?;
    let text = audience.configured_hint(config)?;
    Some(match audience {
        GuidanceAudience::Root => Cow::Borrowed(DEFERRED_ROOT_USAGE_HINT_TEXT),
        GuidanceAudience::Worker => Cow::Owned(render_usage_hint(text, config)),
    })
}

/// The configured guidance, deferred or not, that the locator serves.
pub(crate) fn full_usage_hint_text(
    turn_context: &TurnContext,
    session_source: &SessionSource,
) -> Option<String> {
    let config = &turn_context.config.multi_agent_v2;
    let text = guidance_audience(session_source)?.configured_hint(config)?;
    Some(render_usage_hint(text, config))
}

fn render_usage_hint(text: &str, config: &MultiAgentV2Config) -> String {
    const CAPACITY_SUFFIX: &str = " concurrent executions including the root, not a count of free slots or a workload budget.";
    let slots = config.max_concurrent_threads_per_session;
    let effective = config.child_capacity() + 1;
    if effective < slots {
        return format!("{text}\nThe configured limit is {slots}; the runtime supports {effective}{CAPACITY_SUFFIX}");
    }
    format!("{text}\nThe configured limit is {slots}{CAPACITY_SUFFIX}")
}

enum GuidanceAudience {
    Root,
    Worker,
}

impl GuidanceAudience {
    fn configured_hint<'a>(&self, config: &'a MultiAgentV2Config) -> Option<&'a str> {
        match self {
            Self::Root => config.root_agent_usage_hint_text.as_deref(),
            Self::Worker => config.subagent_usage_hint_text.as_deref(),
        }
    }
}

// An absent configured hint disables only the hint, not the delegation policy.
fn guidance_audience(session_source: &SessionSource) -> Option<GuidanceAudience> {
    match session_source {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. }) => Some(GuidanceAudience::Worker),
        SessionSource::Cli
        | SessionSource::VSCode
        | SessionSource::Exec
        | SessionSource::Mcp
        | SessionSource::Custom(_)
        | SessionSource::Unknown => Some(GuidanceAudience::Root),
        SessionSource::SubAgent(_) => None,
    }
}

pub(super) fn policy_instructions(
    session_source: &SessionSource,
) -> Option<MultiAgentModeInstructions> {
    guidance_audience(session_source).map(|_| MultiAgentModeInstructions)
}
