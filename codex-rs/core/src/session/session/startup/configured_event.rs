//! Owns what clients are told once a session is configured.

use std::path::PathBuf;

use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_protocol::SessionId;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::SessionConfiguredEvent;

use super::thread_identity::ThreadLineage;
use crate::session::INITIAL_SUBMIT_ID;
use crate::session::session::SessionConfiguration;

pub(super) fn session_configured_event(
    session_id: SessionId,
    lineage: &ThreadLineage,
    session_configuration: &SessionConfiguration,
    session_reasoning_effort: Option<ReasoningEffortConfig>,
    initial_messages: Option<Vec<EventMsg>>,
    rollout_path: PathBuf,
) -> Event {
    let ThreadLineage {
        thread_id,
        forked_from_id,
        parent_thread_id,
        ..
    } = *lineage;
    Event {
        id: INITIAL_SUBMIT_ID.to_owned(),
        msg: EventMsg::SessionConfigured(SessionConfiguredEvent {
            session_id,
            thread_id,
            forked_from_id,
            parent_thread_id,
            thread_source: session_configuration.thread_source.clone(),
            thread_name: session_configuration.thread_name.clone(),
            model: session_configuration.model.clone(),
            model_provider_id: OPENAI_PROVIDER_ID.to_owned(),
            service_tier: session_configuration.service_tier.clone(),
            approval_policy: session_configuration.approval_policy.value(),
            permission_profile: session_configuration.permission_profile(),
            active_permission_profile: session_configuration.active_permission_profile(),
            cwd: session_configuration.cwd().clone(),
            reasoning_effort: session_reasoning_effort,
            initial_messages,
            rollout_path: Some(rollout_path),
        }),
    }
}
