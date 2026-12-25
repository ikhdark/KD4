//! Owns the analytics fact describing a turn's resolved configuration.

use codex_analytics::TurnResolvedConfigFact;
use codex_analytics::TurnSubmissionType;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::user_input::UserInput;

use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

#[tracing::instrument(
    target = "codex_core::session::turn",
    level = "trace",
    skip_all,
    fields(input_count = input.len())
)]
pub(in crate::session::turn) async fn track_turn_resolved_config_analytics(
    sess: &Session,
    turn_context: &TurnContext,
    input: &[TurnInput],
) {
    let (thread_config, is_first_turn) = {
        let mut state = sess.state.lock().await;
        (
            state.session_configuration.thread_config_snapshot(),
            state.take_next_turn_is_first(),
        )
    };
    sess.services
        .analytics_events_client
        .track_turn_resolved_config(TurnResolvedConfigFact {
            turn_id: turn_context.sub_id.clone(),
            thread_id: sess.thread_id.to_string(),
            num_input_images: input
                .iter()
                .filter_map(|item| match item {
                    TurnInput::UserInput { content, .. } => Some(content.as_slice()),
                    TurnInput::ResponseItem(_)
                    | TurnInput::AdditionalContext { .. }
                    | TurnInput::InternalResponseItem(_)
                    | TurnInput::InterAgentCommunication(_) => None,
                })
                .flatten()
                .filter(|item| {
                    matches!(item, UserInput::Image { .. } | UserInput::LocalImage { .. })
                })
                .count(),
            submission_type: Some(turn_submission_type(input)),
            session_source: thread_config.session_source,
            model: turn_context.model_info.slug.clone(),
            model_provider: codex_model_provider_info::OPENAI_PROVIDER_ID.to_owned(),
            permission_profile: turn_context.permission_profile(),
            permission_profile_cwd: turn_context.cwd().to_path_buf(),
            reasoning_effort: turn_context.current_reasoning_effort(),
            reasoning_summary: Some(turn_context.reasoning_summary),
            service_tier: turn_context
                .config
                .service_tier
                .as_deref()
                .and_then(ServiceTier::from_request_value),
            approval_policy: turn_context.approval_policy.value(),
            sandbox_network_access: turn_context.network_sandbox_policy().is_enabled(),
            personality: turn_context.personality,
            workspace_kind: turn_context.turn_metadata_state.workspace_kind(),
            is_first_turn,
        });
}

fn turn_submission_type(input: &[TurnInput]) -> TurnSubmissionType {
    if input.is_empty() {
        TurnSubmissionType::Queued
    } else {
        TurnSubmissionType::Default
    }
}
