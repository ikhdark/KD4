//! Owns which contributed context fits the budget, and what stands in for the rest.

use codex_context_fragments::ModelContextBudget;
use codex_extension_api::PromptFragment;
use codex_extension_api::PromptSlot;
use codex_protocol::protocol::ContextFragmentDigest;

use super::RenderedFragment;
use super::rendered_context_contribution_bytes;
use super::take_prompt_fragment_with_identity;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

const RECOVERY_UNAVAILABLE: &str = "Recovery unavailable:";
const POLICY_INCOMPLETE: &str =
    "Required policy INCOMPLETE: no policy excerpt was admitted. Do not proceed with actions requiring it until recovered in full.";
const CONTRIBUTION_INCOMPLETE: &str =
    "Context contribution INCOMPLETE: the producer still returned this source, but its body exceeded the admission budget. This is not a source removal. Recover it before relying on its contents.";

impl Session {
    pub(super) async fn admit_context_contributions(
        &self,
        turn_context: &TurnContext,
        retention_digests: Option<&[ContextFragmentDigest]>,
        retained_contributions: Vec<RenderedFragment>,
        contributions: Vec<(String, usize, PromptFragment)>,
    ) -> Vec<RenderedFragment> {
        let mut extension_context_budget = ModelContextBudget::default();
        for (_, slot, text) in &retained_contributions {
            // These messages carry forward prior context even if it no longer
            // fits, but their full cost reduces admission for new material.
            let charge =
                rendered_context_contribution_bytes(*slot, text.clone(), &turn_context.sub_id);
            if !extension_context_budget.try_take_bytes(charge) {
                extension_context_budget = ModelContextBudget::new(0);
            }
        }
        let mut rendered_turn_context_fragments = retained_contributions;
        for (key, index, fragment) in contributions {
            let policy = fragment.slot() == PromptSlot::DeveloperPolicy;
            let admitted = take_prompt_fragment_with_identity(
                fragment.clone(),
                &mut extension_context_budget,
                &turn_context.sub_id,
                index,
            );
            let admitted = if admitted.is_none()
                && (policy
                    || retention_digests
                        .into_iter()
                        .flatten()
                        .any(|digest| digest.key == key))
            {
                let source = if policy { "extension_policy" } else { "extension_context" };
                let body = serde_json::json!([{
                    "role": if fragment.slot() == PromptSlot::ContextualUser { "user" } else { "developer" },
                    "producer": key, "text": fragment.text(),
                }]);
                let recovery = match self.retain_context_source(source, body).await {
                    Ok(recovery) => recovery.to_string(),
                    Err(error) => format!("{RECOVERY_UNAVAILABLE} {error}"),
                };
                let incomplete = if policy { POLICY_INCOMPLETE } else { CONTRIBUTION_INCOMPLETE };
                let notice = format!("{incomplete} {recovery}");
                Some((
                    if fragment.slot() == PromptSlot::ContextualUser {
                        PromptSlot::ContextualUser
                    } else {
                        PromptSlot::SeparateDeveloper
                    },
                    crate::stable_context::turn_contribution_text(index, &notice),
                ))
            } else {
                admitted
            };
            let Some((slot, text)) = admitted else {
                continue;
            };
            rendered_turn_context_fragments.push((key, slot, text));
        }
        rendered_turn_context_fragments
    }
}
