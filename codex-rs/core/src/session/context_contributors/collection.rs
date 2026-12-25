//! Owns collecting the extension context of one projection.

use codex_extension_api::PromptSlot;
use codex_protocol::protocol::ContextFragmentDigest;

use super::CONTRIBUTION_SCOPE;
use super::RenderedFragment;
use super::context_contribution_index;
use super::retention::retained_contributions;
use crate::context_manager::ContextManager;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

pub(in crate::session) const CONTRIBUTION_KEY_PREFIX: &str = "turn-contributor:";
const CONTRIBUTOR_UNAVAILABLE: &str =
    "is temporarily unavailable, not authoritatively empty. No accepted same-scope contribution is retained.";

pub(in crate::session) struct ContributedContext {
    pub(in crate::session) rendered_turn_context_fragments: Vec<RenderedFragment>,
    /// Notices for contributors that neither answered nor left accepted context.
    pub(in crate::session) unavailable_items: Vec<(PromptSlot, String)>,
}

impl Session {
    pub(in crate::session) async fn collect_context_contributions(
        &self,
        turn_context: &TurnContext,
        estimate: bool,
        represented_digests: Option<&[ContextFragmentDigest]>,
        retained_history: &ContextManager,
    ) -> ContributedContext {
        let mut contributions = Vec::new();
        let mut unavailable_items = Vec::new();
        let fallback_digests = if represented_digests.is_none() {
            self.current_fragment_digests().await
        } else {
            None
        };
        let retention_digests = represented_digests.or(fallback_digests.as_deref());
        let mut all_retained = Vec::new();
        let batches = self.poll_context_contributors(estimate).await;
        for (producer, batch) in batches.into_iter().enumerate() {
            let prefix = format!("{CONTRIBUTION_KEY_PREFIX}{CONTRIBUTION_SCOPE}:{producer}:");
            let Some(batch) = batch else {
                let retained = retained_contributions(&prefix, retention_digests, retained_history);
                if retained.is_empty() {
                    unavailable_items.push((PromptSlot::SeparateDeveloper, format!(
                        "Context contributor {CONTRIBUTION_SCOPE}:{producer} {CONTRIBUTOR_UNAVAILABLE}"
                    )));
                }
                all_retained.extend(retained);
                continue;
            };
            for (fragment_index, fragment) in batch.into_iter().enumerate() {
                // Pair registration and source-local positions before admission.
                let index = context_contribution_index(producer, fragment_index);
                contributions.push((format!("{prefix}{index}"), index, fragment));
            }
        }
        contributions
            .sort_by_key(|(_, _, fragment)| fragment.slot() != PromptSlot::DeveloperPolicy);
        let rendered_turn_context_fragments = self
            .admit_context_contributions(
                turn_context,
                estimate,
                retention_digests,
                all_retained,
                contributions,
            )
            .await;
        ContributedContext {
            rendered_turn_context_fragments,
            unavailable_items,
        }
    }
}
