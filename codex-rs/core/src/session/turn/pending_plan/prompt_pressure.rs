//! Project the prompt and pending body growth against the active accounting scope.

use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::models::ResponseItem;
use codex_protocol::user_input::UserInput;

use crate::context::is_startup_contextual_user_fragment;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::ToolRouter;

use super::super::context_maintenance::ProjectedPromptPressure;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PendingTokenEstimate {
    /// Pending growth excludes fixed components already in the prepared prompt.
    pub(super) pending_tokens: i64,
    pub(super) fixed_tokens: i64,
    /// Incoming items are not part of the committed history a compactor can reduce.
    pub(super) input_tokens: i64,
    pub(super) body_growth_tokens: i64,
    has_real_user_boundary: bool,
}

pub(super) async fn estimate_pending_additional_context_tokens(sess: &Session, input: &[TurnInput]) -> i64 {
    let maps = input
        .iter()
        .filter_map(|item| match item {
            TurnInput::AdditionalContext { values, .. } => Some(values),
            _ => None,
        })
        .collect::<Vec<_>>();
    if maps.is_empty() {
        return 0;
    }
    let mut preview = {
        let state = sess.state.lock().await;
        if maps
            .iter()
            .all(|values| state.additional_context.is_current(values))
        {
            return 0;
        }
        state.additional_context.clone()
    };
    maps.into_iter()
        .flat_map(|values| preview.merge(values.clone()))
        .map(ResponseItem::from)
        .map(|item| crate::context_manager::estimate_item_token_count(&item))
        .fold(0i64, i64::saturating_add)
}

pub(super) fn estimate_pending_tokens(
    input: &[TurnInput],
    injection_items: &[ResponseItem],
    context_update_items: &[ResponseItem],
    router: &ToolRouter,
    initial_context: bool,
) -> PendingTokenEstimate {
    use crate::context_manager::estimate_item_token_count;
    let is_real_user_boundary = |item: &ResponseItem| {
        matches!(item, ResponseItem::Message { role, .. } if role == "user")
            && crate::context_manager::is_user_turn_boundary(item)
    };
    let mut has_real_user_boundary = false;
    let input_tokens = input.iter().fold(0i64, |tokens, item| {
        let item_tokens = match item {
            TurnInput::UserInput { content, .. } => {
                // Estimate local images without doing filesystem/image processing during
                // admission. Inline images retain their metadata for the shared estimator.
                let mut content: Vec<UserInput> = content
                    .iter()
                    .map(|item| match item {
                        UserInput::LocalImage { detail, .. } => UserInput::Image {
                            image_url: "data:image/png;base64,".to_string(),
                            detail: *detail,
                        },
                        item => item.clone(),
                    })
                    .collect();
                Session::estimate_attachment_projection(&mut content);
                let item =
                    ResponseItem::from(codex_protocol::models::ResponseInputItem::from(content));
                has_real_user_boundary |= matches!(
                    &item, ResponseItem::Message { content, .. } if !content.is_empty()
                ) && is_real_user_boundary(&item);
                estimate_item_token_count(&item)
            }
            TurnInput::ResponseItem(item) => {
                has_real_user_boundary |= is_real_user_boundary(item);
                estimate_item_token_count(item)
            }
            TurnInput::InternalResponseItem(item) => estimate_item_token_count(item),
            // The source owner estimates the actual ordered delta, not the
            // supplied map (which can be unchanged and deliver nothing).
            TurnInput::AdditionalContext { .. } => 0,
            TurnInput::InterAgentCommunication(communication) => {
                estimate_item_token_count(&communication.to_model_input_item())
            }
        };
        tokens.saturating_add(item_tokens)
    });
    let mut injection_tokens = 0i64;
    let mut body_injection_tokens = 0i64;
    for item in injection_items {
        let tokens = estimate_item_token_count(item);
        injection_tokens = injection_tokens.saturating_add(tokens);
        let stable = matches!(item, ResponseItem::Message { role, content, .. }
            if role == "user" && !content.is_empty()
            && content.iter().all(is_startup_contextual_user_fragment));
        if !stable {
            body_injection_tokens = body_injection_tokens.saturating_add(tokens);
        }
    }
    let context_update_tokens = context_update_items.iter().fold(0i64, |tokens, item| {
        tokens.saturating_add(estimate_item_token_count(item))
    });
    let tool_tokens = i64::try_from(
        router
            .model_visible_schemas()
            .serialized()
            .len()
            .div_ceil(4),
    )
    .unwrap_or(i64::MAX);
    PendingTokenEstimate {
        input_tokens,
        fixed_tokens: tool_tokens,
        pending_tokens: input_tokens
            .saturating_add(injection_tokens)
            .saturating_add(context_update_tokens),
        body_growth_tokens: input_tokens
            .saturating_add(body_injection_tokens)
            .saturating_add(if initial_context {
                0
            } else {
                context_update_tokens
            }),
        has_real_user_boundary,
    }
}

pub(super) async fn projected_prompt_pressure(
    sess: &Session,
    turn_context: &TurnContext,
    router: &ToolRouter,
    pending_token_estimate: PendingTokenEstimate,
) -> ProjectedPromptPressure {
    let body_after_prefix = matches!(
        turn_context.config.model_auto_compact_token_limit_scope,
        AutoCompactTokenLimitScope::BodyAfterPrefix
    );
    // Match the composed request policy, including validation, authorization
    // and answer-delivery overlays. The raw model policy cannot match the
    // immutable basis recorded by sampling_attempt.
    let instructions = super::super::validation_mode_base_instructions(turn_context).await;
    let (history, auto_compact_window, calibration) =
        sess.projected_prompt_state(body_after_prefix).await;
    let (active_context_tokens, committed_history_tokens) = history.projected_token_estimates(
        &instructions,
        &turn_context.model_info.input_modalities,
        pending_token_estimate.has_real_user_boundary,
    );
    let model = &turn_context.model_info.slug;
    let scope_limit = turn_context.model_info.auto_compact_body_limit(
        auto_compact_window.and_then(|window| window.prefill_input_tokens),
    );
    let calibrated_local_prompt = calibration.estimate(
        model,
        committed_history_tokens.unwrap_or(active_context_tokens)
            .saturating_add(pending_token_estimate.fixed_tokens)
            .saturating_add(pending_token_estimate.pending_tokens),
    );
    // Calibration changes only the local estimate, never the measured-usage
    // floor or the configured compaction/context-window limits.
    let mut total_tokens = projected_prompt_tokens_from_estimates(
        active_context_tokens,
        calibrated_local_prompt,
        0,
        pending_token_estimate.body_growth_tokens,
    );
    // Never let a fallback whole-history estimate masquerade as metered
    // usage across an instruction boundary. Keep it if any view is unbound.
    let mut active = active_context_tokens;
    let measured = history.measured_projection_floor(active);
    let floor = measured.saturating_add(pending_token_estimate.body_growth_tokens);
    // Check both directions: even when the scalar is below the measured
    // floor, the full suffix or an upward calibration can still cross a limit.
    if calibration.has_measured_prefix(model) {
        let prepared = history.preview_sampling_prompt(&turn_context.model_info.input_modalities);
        let [input, stable_context_fallback_input, tool_history_fallback_input,
            stable_context_tool_history_fallback_input] = prepared.shared_prompt_projections();
        let prompt = crate::client_common::Prompt {
            input,
            replay_snapshot: Some(prepared.sampling_replay_snapshot()),
            stable_context_fallback_input,
            tool_history_fallback_input,
            stable_context_tool_history_fallback_input,
            base_instructions: instructions.text.as_str().into(),
            tools: router.model_visible_schemas(),
            output_schema: turn_context.final_output_json_schema.as_ref()
                .map(|schema| std::sync::Arc::clone(schema.request_schema())),
            ..Default::default()
        };
        let bases = prompt.get_formatted_admission_views().into_iter()
            .map(|input| prompt.calibration_basis_for_provider_view(input, 0))
            .collect::<Vec<_>>();
        let bound = bases.iter().try_fold(0_i64, |max, basis| {
            calibration.estimate_bound_prompt(model, basis)
                .map(|estimate| max.max(estimate))
        });
        if let Some(bound) = bound {
            let revised = floor.max(bound.saturating_add(pending_token_estimate.pending_tokens));
            // A rewrite can invalidate calibration. If pressure remains,
            // cover both the triggering estimate and the local rewrite cost.
            let calibrated_active = if measured < active { measured.max(bound) } else { active };
            let scoped = if body_after_prefix {
                calibrated_active.saturating_sub(auto_compact_window.as_ref()
                    .and_then(|window| window.prefill_input_tokens)
                    .unwrap_or(calibrated_active))
                    .saturating_add(pending_token_estimate.body_growth_tokens)
            } else {
                revised
            };
            if turn_context.model_context_window().is_none_or(|limit| revised < limit)
                && scope_limit.is_none_or(|limit| scoped < limit)
            {
                active = calibrated_active;
                total_tokens = revised;
            } else {
                active = active.max(calibrated_active);
                total_tokens = total_tokens.max(revised);
            }
        }
    }
    let mut auto_compact_scope_tokens = match turn_context.config.model_auto_compact_token_limit_scope {
        AutoCompactTokenLimitScope::Total => total_tokens,
        AutoCompactTokenLimitScope::BodyAfterPrefix => {
            let baseline = auto_compact_window
                .as_ref()
                .and_then(|window| window.prefill_input_tokens)
                .unwrap_or(active);
            active
                .saturating_sub(baseline)
                .saturating_add(pending_token_estimate.body_growth_tokens)
                .max(0)
        }
    };
    // Once relief is needed, a rewrite loses the measured history anchor.
    // Price pending growth against that local history too, without turning
    // the local estimate into a pressure trigger on a fitting request.
    if body_after_prefix
        && (turn_context.model_context_window().is_some_and(|limit| total_tokens >= limit)
            || scope_limit.is_some_and(|limit| auto_compact_scope_tokens >= limit))
        && let (Some(local), Some(prefill)) = (committed_history_tokens, auto_compact_window.and_then(|window| window.prefill_input_tokens))
    {
        auto_compact_scope_tokens = auto_compact_scope_tokens.max(
            local.saturating_sub(prefill).saturating_add(pending_token_estimate.body_growth_tokens),
        );
    }
    ProjectedPromptPressure {
        total_tokens,
        auto_compact_scope_tokens,
    }
}

fn projected_prompt_tokens_from_estimates(
    active_context_tokens: i64,
    committed_history_tokens: i64,
    pending_token_estimate: i64,
    pending_body_growth_tokens: i64,
) -> i64 {
    let locally_estimated_prompt = committed_history_tokens.saturating_add(pending_token_estimate);
    let server_usage_with_pending_body =
        active_context_tokens.saturating_add(pending_body_growth_tokens);
    locally_estimated_prompt.max(server_usage_with_pending_body)
}
