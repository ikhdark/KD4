//! Owns the order of the messages that make up a full context.

mod developer_guidance;
mod fragment_identity;
mod world_state_messages;

use super::*;
use super::context_contributors::collection::ContributedContext;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ContextFragmentDigest;
use crate::context::ContextualUserFragment;
use crate::context::world_state::WorldStateSnapshot;
use developer_guidance::DeveloperGuidance;
use developer_guidance::developer_guidance;
use fragment_identity::fingerprint_fragments;
use world_state_messages::WorldStateMessages;
use world_state_messages::render_world_state;
use super::context_contributors::collection::CONTRIBUTION_KEY_PREFIX;

impl Session {
    pub(super) async fn build_context_candidate(
        &self,
        turn_context: &TurnContext,
        world_state: &WorldState,
        estimate: bool,
        represented_context: Option<&TurnContextItem>,
        represented_digests: Option<&[ContextFragmentDigest]>,
        staged_world_state: Option<&WorldStateSnapshot>,
    ) -> InitialContextBuild {
        let mut contextual_user_sections = Vec::<String>::with_capacity(2);
        let stable_contextual_user_sections = Vec::<String>::with_capacity(2);
        let (previous_turn_settings, session_source, retractable) = {
            let state = self.state.lock().await;
            (
                state.previous_turn_settings(),
                state.session_configuration.session_source.clone(),
                crate::stable_context::retractable_markers(state.history.raw_items()),
            )
        };
        // The previous model and catalog withdrawals are runtime state, not
        // reusable policy. Keep their developer authority in a separate message.
        let runtime_developer_sections =
            crate::context_manager::updates::build_model_switch_update_item(
                previous_turn_settings.as_ref(),
                turn_context,
            )
            .into_iter()
            .collect::<Vec<_>>();

        let DeveloperGuidance {
            mut developer_sections,
            stable_developer_sections,
        } = developer_guidance(self, turn_context, represented_context, &retractable);
        let retained_history = self.clone_history().await;
        let disabled_builtin_items = crate::stable_context::disabled_builtin_retractions(
            retained_history.raw_items(),
            turn_context.config.include_permissions_instructions,
            turn_context.config.include_environment_context,
            self.features.enabled(Feature::Personality),
        );
        let ContributedContext {
            rendered_turn_context_fragments,
            unavailable_items,
        } = self
            .collect_context_contributions(
                turn_context,
                estimate,
                represented_digests,
                &retained_history,
            )
            .await;
        // Opaque extension contributions never share a message with typed stable
        // permissions/capabilities. Keep conservative stable classification intact.
        let multi_agent_v2_usage_hint_text = (turn::agent_surface_stage(self, turn_context)
            != crate::tools::exposure::AgentSurfaceStage::Prohibited)
            .then(|| multi_agents::usage_hint_text(turn_context, &session_source))
            .flatten();
        let multi_agent_v2_usage_hint_sections = multi_agent_v2_usage_hint_text.as_deref().map(|text|
            crate::stable_context::multi_agent_usage_hint_sections(Some(text))
        );

        let delegation_policy = multi_agents::policy_instructions(&turn_context.session_source)
            .map(ContextualUserFragment::into);
        let mut stable_items = Vec::new();
        stable_items.extend(delegation_policy.iter().cloned());
        stable_items.extend(
            Self::build_context_contribution_items_from_rendered_fragments(
                unavailable_items.clone(),
            ),
        );
        if let Some(message) =
            crate::context_manager::updates::build_developer_update_item(stable_developer_sections)
        {
            stable_items.push(message);
        }
        if let Some(usage_hint_sections) = multi_agent_v2_usage_hint_sections.clone()
            && let Some(usage_hint_message) =
                crate::context_manager::updates::build_developer_update_item(usage_hint_sections)
        {
            stable_items.push(usage_hint_message);
        }
        if let Some(message) = crate::context_manager::updates::build_contextual_user_message(
            stable_contextual_user_sections,
        ) {
            stable_items.push(message);
        }
        // Model catalog approval wording can change without a model slug/settings
        // change. The typed TurnContextItem cannot reconstruct that prior text, so
        // retain the rendered permission identity in the existing fragment receipt.
        let rendered_permissions =
            turn_context
                .config
                .include_permissions_instructions
                .then(|| {
                    crate::context_manager::updates::render_permissions(
                        turn_context,
                        self.services.exec_policy.current().as_ref(),
                        turn_context.cwd(),
                    )
                });
        let fragment_digests = fingerprint_fragments(
            &stable_items,
            turn_context,
            rendered_permissions.as_ref(),
            &rendered_turn_context_fragments,
        );
        let mut turn_context_items = Self::build_context_contribution_items_from_rendered_fragments(
            rendered_turn_context_fragments
                .into_iter()
                .map(|(_, slot, text)| (slot, text))
                .chain(unavailable_items)
                .collect(),
        );
        if let Some(retractions) = crate::context_manager::updates::build_developer_update_item(
            crate::stable_context::turn_contribution_authority_retractions(
                retained_history.raw_items(),
                &turn_context_items,
            ),
        ) {
            // Keep the replacement last for latest-value projection while the
            // old developer authority explicitly releases its prior policy.
            turn_context_items.insert(0, retractions);
        }
        let full_context_required = !disabled_builtin_items.is_empty()
            || represented_context.is_none()
            // A context snapshot without provenance cannot attest to the
            // canonical policy. The stable-item writer still deduplicates it.
            || (delegation_policy.is_some() && represented_digests.is_none())
            || represented_digests.is_some_and(|represented| {
                !represented
                    .iter()
                    .filter(|digest| !digest.key.starts_with(CONTRIBUTION_KEY_PREFIX))
                    .eq(fragment_digests
                        .iter()
                        .filter(|digest| !digest.key.starts_with(CONTRIBUTION_KEY_PREFIX)))
            });
        if !full_context_required {
            // Typed settings and world state have their own delta paths. Poll live
            // contributors above, but avoid rendering a full candidate that those
            // paths would immediately discard. The snapshot is only used for full
            // candidates; the delta path derives its accepted snapshot from history.
            return InitialContextBuild {
                full_context_required,
                items: Vec::new(),
                turn_context_items,
                world_state_snapshot: WorldStateSnapshot::default(),
                fragment_digests,
            };
        }
        if let Some(permissions) = rendered_permissions {
            developer_sections.insert(0, permissions);
        }

        let WorldStateMessages {
            world_state_items,
            environment_time,
            world_state_delta_items,
            delivered_world_state_snapshot,
        } = render_world_state(
            represented_context.is_some(),
            staged_world_state,
            world_state,
            &retained_history,
            &mut contextual_user_sections,
            &mut developer_sections,
        );

        let mut items = Vec::with_capacity(6 + world_state_items.len());
        if let Some(developer_message) =
            crate::context_manager::updates::build_developer_update_item(developer_sections)
        {
            items.push(developer_message);
        }
        if let Some(usage_hint_sections) = multi_agent_v2_usage_hint_sections
            && !crate::stable_context::is_redundant_retraction(&usage_hint_sections, &retractable)
            && let Some(usage_hint_message) =
                crate::context_manager::updates::build_developer_update_item(usage_hint_sections)
        {
            items.push(usage_hint_message);
        }
        items.extend(delegation_policy);
        if let Some(contextual_user_message) =
            crate::context_manager::updates::build_contextual_user_message(contextual_user_sections)
        {
            items.push(contextual_user_message);
        }

        items.extend(crate::context_manager::updates::build_developer_update_item(
            runtime_developer_sections,
        ));

        items.extend(world_state_items);

        // Keep clock changes out of the message carrying stable user context.
        if let Some(message) = crate::context_manager::updates::build_contextual_user_message(
            environment_time,
        ) {
            items.push(message);
        }

        // Preserve live delta ordering: a repository observation follows the
        // user instruction update it describes, just as on the delta-only path.
        items.extend(world_state_delta_items);

        // Compaction installs these items directly into replacement history.
        items.extend(disabled_builtin_items);
        items.extend(turn_context_items.iter().cloned());
        for item in &mut items {
            crate::stable_context::mark_trusted_stable_context_item(item);
            item.set_turn_id_if_missing(&turn_context.sub_id);
        }
        InitialContextBuild {
            full_context_required,
            items,
            turn_context_items,
            world_state_snapshot: delivered_world_state_snapshot,
            fragment_digests,
        }
    }
}

pub(super) struct InitialContextBuild {
    pub(super) full_context_required: bool,
    pub(super) items: Vec<ResponseItem>,
    pub(super) turn_context_items: Vec<ResponseItem>,
    pub(super) world_state_snapshot: WorldStateSnapshot,
    pub(super) fragment_digests: Vec<ContextFragmentDigest>,
}
