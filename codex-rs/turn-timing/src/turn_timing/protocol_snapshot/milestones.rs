//! Projects milestones with the pre-output client phases.

use codex_protocol::protocol::TurnTimingMilestones;
use codex_protocol::protocol::TurnTimingPreFirstModelOutput;

use super::public_ms;
use super::public_ns;

pub(super) fn milestone_rows(
    profile: &super::super::TurnTimingProfile,
    saturation_count: &mut u32,
) -> (TurnTimingMilestones, Option<TurnTimingPreFirstModelOutput>) {
    let milestones = TurnTimingMilestones {
        turn_worker_started_ms: profile
            .milestones
            .turn_worker_started_ns
            .map(|value| public_ms(value, saturation_count)),
        first_request_preparation_started_ms: profile
            .milestones
            .first_request_preparation_started_ns
            .map(|value| public_ms(value, saturation_count)),
        user_input_recorded_ms: profile
            .milestones
            .user_input_recorded_ns
            .map(|value| public_ms(value, saturation_count)),
        first_tool_accepted_ms: profile
            .milestones
            .first_tool_accepted_ns
            .map(|value| public_ms(value, saturation_count)),
        first_tool_gate_admitted_ms: profile
            .milestones
            .first_tool_gate_admitted_ns
            .map(|value| public_ms(value, saturation_count)),
        first_tool_handler_entry_ms: profile
            .milestones
            .first_tool_handler_entry_ns
            .map(|value| public_ms(value, saturation_count)),
        first_useful_tool_accepted_ms: profile
            .milestones
            .first_useful_tool_accepted_ns
            .map(|value| public_ms(value, saturation_count)),
        first_useful_tool_gate_admitted_ms: profile
            .milestones
            .first_useful_tool_gate_admitted_ns
            .map(|value| public_ms(value, saturation_count)),
        first_useful_action_ms: profile
            .milestones
            .first_useful_action_ns
            .map(|value| public_ms(value, saturation_count)),
        first_successful_useful_action_ms: profile
            .milestones
            .first_successful_useful_action_ns
            .map(|value| public_ms(value, saturation_count)),
        first_infrastructure_action_ms: profile
            .milestones
            .first_infrastructure_action_ns
            .map(|value| public_ms(value, saturation_count)),
        first_tool_discovery_action_ms: profile
            .milestones
            .first_tool_discovery_action_ns
            .map(|value| public_ms(value, saturation_count)),
        first_domain_action_ms: profile
            .milestones
            .first_domain_action_ns
            .map(|value| public_ms(value, saturation_count)),
        first_successful_domain_action_ms: profile
            .milestones
            .first_successful_domain_action_ns
            .map(|value| public_ms(value, saturation_count)),
        first_model_output_ms: profile
            .milestones
            .first_model_output_ns
            .map(|value| public_ms(value, saturation_count)),
        first_actionable_output_ms: profile
            .milestones
            .first_actionable_output_ns
            .map(|value| public_ms(value, saturation_count)),
        first_visible_output_ms: profile
            .milestones
            .first_visible_output_ns
            .map(|value| public_ms(value, saturation_count)),
        first_agent_message_ms: profile
            .milestones
            .first_agent_message_ns
            .map(|value| public_ms(value, saturation_count)),
        first_assistant_text_ms: profile
            .milestones
            .first_assistant_text_ns
            .map(|value| public_ms(value, saturation_count)),
        first_assistant_text_item_id: profile.milestones.first_assistant_text_item_id.clone(),
        first_assistant_text_phase: profile.milestones.first_assistant_text_phase.clone(),
    };
    let pre_first_model_output =
        profile
            .pre_first_model_output
            .as_ref()
            .map(|timing| TurnTimingPreFirstModelOutput {
                captured_at_ns: public_ns(timing.captured_at_ns, saturation_count),
                first_request_dispatch_ready_ns: public_ns(
                    timing.first_request_dispatch_ready_ns,
                    saturation_count,
                ),
                client_critical_path_ns: public_ns(
                    timing.client_critical_path_ns,
                    saturation_count,
                ),
                attributed_client_union_ns: public_ns(
                    timing.attributed_client_union_ns,
                    saturation_count,
                ),
                unattributed_pre_output_ns: public_ns(
                    timing.unattributed_pre_output_ns,
                    saturation_count,
                ),
                history_snapshot_ns: public_ns(
                    timing.history_snapshot_ns,
                    saturation_count,
                ),
                normalization_ns: public_ns(timing.normalization_ns, saturation_count),
                prompt_construction_ns: public_ns(
                    timing.prompt_construction_ns,
                    saturation_count,
                ),
                request_transformation_ns: public_ns(
                    timing.request_transformation_ns,
                    saturation_count,
                ),
                serialization_ns: public_ns(timing.serialization_ns, saturation_count),
                transport_readiness_ns: public_ns(
                    timing.transport_readiness_ns,
                    saturation_count,
                ),
            });
    (milestones, pre_first_model_output)
}
