//! Owns collecting the extension context of one projection.

use codex_context_fragments::ModelContextBudget;

use super::CONTRIBUTION_SCOPE;
use super::RenderedFragment;
use super::context_contribution_index;
use super::take_prompt_fragment_with_identity;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

pub(in crate::session) const CONTRIBUTION_KEY_PREFIX: &str = "turn-contributor:";

impl Session {
    /// Contributors answer from memory, in registration order.
    pub(in crate::session) async fn collect_context_contributions(
        &self,
        turn_context: &TurnContext,
    ) -> Vec<RenderedFragment> {
        let mut budget = ModelContextBudget::default();
        let mut rendered = Vec::new();
        for (producer, contributor) in self.services.extensions.context_contributors().iter().enumerate() {
            let fragments = contributor.contribute_thread_context(
                &self.services.session_extension_data,
                &self.services.thread_extension_data,
            ).await;
            for (fragment_index, fragment) in fragments.into_iter().enumerate() {
                // Pair registration and source-local positions before admission.
                let index = context_contribution_index(producer, fragment_index);
                if let Some(text) = take_prompt_fragment_with_identity(
                    &fragment, &mut budget, &turn_context.sub_id, index,
                ) {
                    rendered.push((format!("{CONTRIBUTION_KEY_PREFIX}{CONTRIBUTION_SCOPE}:{producer}:{index}"), text));
                }
            }
        }
        rendered
    }
}
