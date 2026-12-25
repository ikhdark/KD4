//! Estimating a prepared prompt and deciding whether it may be dispatched.

mod prompt_form;
mod read_offers;

use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use tracing::info;

use crate::client_common::Prompt;
use crate::session::context_window;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

use super::context_maintenance::ProjectedPromptPressure;
use super::context_maintenance::can_defer_compaction_once;
pub(super) use prompt_form::select_admitted_prompt;
pub(crate) use read_offers::ProviderReadOffers;
pub(super) use read_offers::FinishReadOfferMeasurements;
pub(super) use read_offers::project_provider_read_outputs;
pub(super) use read_offers::provider_read_indexes;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

/// Token estimates for the largest transport representation of a prepared prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PromptTokenEstimates {
    /// The content-based local estimate, with no provider calibration.
    pub(crate) local_tokens: i64,
    /// The local estimate with an observed prompt prefix calibrated to its
    /// provider measurement; content past that prefix keeps its local cost.
    pub(crate) calibrated_tokens: i64,
}

/// Estimates immutable prepared inputs, including their eligible full-reseed representations.
/// No session lock is held while projecting or estimating admission candidates.
pub(crate) async fn prompt_token_estimates(
    sess: &Session,
    turn: &TurnContext,
    prompt: &Prompt,
) -> PromptTokenEstimates {
    let inputs = prompt.get_formatted_admission_views();
    let bases = inputs
        .into_iter()
        .map(|input| prompt.calibration_basis_for_provider_view(input, 0))
        .collect::<Vec<_>>();
    let local_tokens = bases
        .iter()
        .map(|basis| basis.local_tokens)
        .max()
        .unwrap_or(0);
    let calibrated_tokens = {
        let state = sess.state.lock().await;
        bases
            .iter()
            .map(|basis| {
                state.prompt_token_calibration.estimate_prompt(
                    &turn.model_info.slug,
                    basis,
                )
            })
            .max()
            .unwrap_or(0)
    };
    PromptTokenEstimates {
        local_tokens,
        calibrated_tokens,
    }
}

pub(super) struct PreparedPromptAdmission {
    pub(super) fits: bool,
    pub(super) local: ProjectedPromptPressure,
    calibrated: ProjectedPromptPressure,
}

pub(super) async fn prepared_prompt_admission(
    sess: &Session,
    turn: &TurnContext,
    prompt: &Prompt,
) -> PreparedPromptAdmission {
    let PromptTokenEstimates {
        local_tokens,
        calibrated_tokens: total,
    } = prompt_token_estimates(sess, turn, prompt).await;
    let (scope, local_scope, prefill) = match turn.config.model_auto_compact_token_limit_scope {
        AutoCompactTokenLimitScope::Total => (total, local_tokens, None),
        // The window's first server-observed request input is its prefix. Until one is
        // observed, the admitted request establishes it: an estimated baseline covers
        // history only, so subtracting it from this full prepared request would charge
        // tool schemas, notices and pending input as body growth. Pre-sampling planning
        // checks pending input against that estimate, and the total-window ceiling below
        // still applies.
        AutoCompactTokenLimitScope::BodyAfterPrefix => {
            let server_prefill = sess
                .state
                .lock()
                .await
                .auto_compact_window_server_observed_prefill();
            (
                server_prefill.map_or(0, |prefill| total.saturating_sub(prefill)),
                server_prefill.map_or(0, |prefill| local_tokens.saturating_sub(prefill)),
                server_prefill,
            )
        }
    };
    let (full_context_window_limit_reached, token_limit_reached) =
        context_window::prepared_context_window_limits_reached(turn, total, scope, prefill);
    // A selected one-request waiver preserves normal tool capability. Recheck
    // the reserve against the immutable prepared prompt, never just the prior receipt.
    let soft_limit_waived = prompt.soft_limit_waiver
        && can_defer_compaction_once(true, total.max(local_tokens), turn.model_context_window());
    PreparedPromptAdmission {
        fits: !(full_context_window_limit_reached
            || (token_limit_reached && !prompt.tool_calls_disabled && !soft_limit_waived)),
        local: ProjectedPromptPressure { total_tokens: local_tokens, auto_compact_scope_tokens: local_scope },
        calibrated: ProjectedPromptPressure { total_tokens: total, auto_compact_scope_tokens: scope },
    }
}

/// Admit immutable prepared inputs, including their eligible full-reseed representations.
pub(super) async fn admit_prepared_prompt(
    sess: &Session,
    turn: &TurnContext,
    prompt: &Prompt,
    computed_admission: Option<PreparedPromptAdmission>,
    terminal_read_projection: bool,
) -> CodexResult<()> {
    if !turn.model_info
        .input_modalities
        .contains(&codex_protocol::openai_models::InputModality::Image)
    {
        let image_count = crate::image_preparation::image_input_count(&prompt.input);
        if image_count != 0 {
            return Err(CodexErr::Fatal(format!(
                "Model {} cannot receive the {image_count} required image attachment(s). Select an image-capable model before continuing.",
                turn.model_info.slug,
            )));
        }
    }
    let admission = match computed_admission {
        Some(admission) => admission,
        None => prepared_prompt_admission(sess, turn, prompt).await,
    };
    if !admission.fits {
        // The turn relieves this projection instead of treating the refusal as
        // a provider overflow.
        if terminal_read_projection {
            info!(target: "codex_core::session::turn",
                cause = "projected_prompt_exceeds_window",
                prompt_budget_verdict = "exceeded",
                recovery_route = "context_relief",
                "terminal read prompt refused by full-window admission",
            );
        }
        let requires_compaction = terminal_read_projection || (prompt.tool_calls_disabled
            && turn.extension_data.get::<ProviderReadOffers>().is_some_and(|offers| {
                prompt.input_sources().into_iter().any(|input| offers.applies_to(input))
            }));
        turn.extension_data.insert(AdmissionRefusedProjection {
            // Keep the crossing that refused dispatch, including an upward
            // calibration. A rewrite can also invalidate a downward calibration,
            // so relief must clear the local projection as well.
            pressure: ProjectedPromptPressure {
                total_tokens: admission.calibrated.total_tokens.max(admission.local.total_tokens),
                auto_compact_scope_tokens: admission
                    .calibrated
                    .auto_compact_scope_tokens
                    .max(admission.local.auto_compact_scope_tokens),
            },
            requires_compaction,
        });
        return Err(CodexErr::ContextWindowExceeded);
    }
    Ok(())
}

/// A prompt that sampling admission refused before dispatch, so the provider
/// never measured it. Relief must cover both the triggering demand and the
/// local estimate used if rewriting the prefix invalidates calibration.
#[derive(Clone, Copy, Debug)]
pub(super) struct AdmissionRefusedProjection {
    pub(super) pressure: ProjectedPromptPressure,
    pub(super) requires_compaction: bool,
}
