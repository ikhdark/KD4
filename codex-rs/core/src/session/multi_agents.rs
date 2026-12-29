use crate::session::turn_context::TurnContext;
use codex_protocol::agent_execution_guidance;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use std::borrow::Cow;

/// Host-owned `read_file` locator for the delegation guidance.
pub(crate) use codex_conversation::MULTI_AGENT_USAGE_HINT_LOCATOR as USAGE_HINT_LOCATOR;

pub(super) fn usage_hint_text(
    turn_context: &TurnContext,
    session_source: &SessionSource,
) -> Cow<'static, str> {
    match guidance_audience(session_source) {
        GuidanceAudience::Root => Cow::Borrowed(agent_execution_guidance::DEFERRED_ROOT_HINT),
        GuidanceAudience::Worker => {
            Cow::Owned(render_usage_hint(turn_context, agent_execution_guidance::WORKER_GUIDE))
        }
    }
}

/// The whole guide, deferred or not, that the locator serves.
pub(crate) fn full_usage_hint_text(
    turn_context: &TurnContext,
    session_source: &SessionSource,
) -> String {
    let guide = match guidance_audience(session_source) {
        GuidanceAudience::Root => agent_execution_guidance::ROOT_GUIDE,
        GuidanceAudience::Worker => agent_execution_guidance::WORKER_GUIDE,
    };
    render_usage_hint(turn_context, guide)
}

fn render_usage_hint(turn_context: &TurnContext, guide: &str) -> String {
    let config = &turn_context.config.multi_agent_v2;
    agent_execution_guidance::with_capacity(
        guide,
        config.max_concurrent_threads_per_session,
        config.child_capacity() + 1,
    )
}

enum GuidanceAudience {
    Root,
    Worker,
}

fn guidance_audience(session_source: &SessionSource) -> GuidanceAudience {
    match session_source {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. }) => GuidanceAudience::Worker,
        SessionSource::Cli
        | SessionSource::VSCode
        | SessionSource::Exec
        | SessionSource::Mcp
        | SessionSource::Custom(_)
        | SessionSource::Unknown => GuidanceAudience::Root,
    }
}
