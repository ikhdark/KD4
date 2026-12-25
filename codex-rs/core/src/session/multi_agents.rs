use crate::config::MultiAgentV2Config;
use crate::context::MultiAgentModeInstructions;
use crate::session::turn_context::TurnContext;
use codex_protocol::agent_execution_guidance;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use std::borrow::Cow;

/// Host-owned `read_file` locator for the configured delegation guidance.
pub(crate) use codex_conversation::MULTI_AGENT_USAGE_HINT_LOCATOR as USAGE_HINT_LOCATOR;

pub(super) fn usage_hint_text<'a>(
    turn_context: &'a TurnContext,
    session_source: &SessionSource,
) -> Option<Cow<'a, str>> {
    let config = &turn_context.config.multi_agent_v2;
    let audience = guidance_audience(session_source)?;
    let text = audience.configured_hint(config)?;
    let hint = match audience {
        GuidanceAudience::Root => Cow::Borrowed(agent_execution_guidance::DEFERRED_ROOT_HINT),
        GuidanceAudience::Worker => Cow::Owned(render_usage_hint(text, config)),
    };
    Some(if text == audience.built_in_guide() {
        hint
    } else {
        Cow::Owned(agent_execution_guidance::with_authority_notice(&hint))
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
    agent_execution_guidance::with_capacity(
        text,
        config.max_concurrent_threads_per_session,
        config.child_capacity() + 1,
    )
}

enum GuidanceAudience {
    Root,
    Worker,
}

impl GuidanceAudience {
    fn built_in_guide(&self) -> &'static str {
        match self {
            Self::Root => agent_execution_guidance::ROOT_GUIDE,
            Self::Worker => agent_execution_guidance::WORKER_GUIDE,
        }
    }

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
