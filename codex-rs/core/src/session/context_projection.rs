use super::*;
use super::context_contributors::*;
use crate::context::AvailableSkillsInstructions;
use crate::context::PersonalitySpecInstructions;
use crate::context::SkillsUsageInstructions;
use crate::default_skill_metadata_budget;
use crate::skills::SkillRenderSideEffects;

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
        let mut developer_sections = Vec::<String>::with_capacity(8);
        let mut contextual_user_sections = Vec::<String>::with_capacity(2);
        let mut host_skill_catalog = Vec::new();
        // Settings and world state have typed baselines and dedicated diff protocols. Fragment
        // receipts intentionally cover only unstructured prompt material that cannot otherwise be
        // compared safely.
        let mut stable_developer_sections = Vec::<String>::with_capacity(4);
        let mut stable_contextual_user_sections = Vec::<String>::with_capacity(2);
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
        let mut runtime_developer_sections =
            crate::context_manager::updates::build_model_switch_update_item(
                previous_turn_settings.as_ref(),
                turn_context,
            )
            .into_iter()
            .collect::<Vec<_>>();

        let projected_instructions = turn_context
            .developer_instructions
            .as_deref()
            .map(crate::context::desktop_instructions::project);
        let configured_developer_instructions =
            crate::stable_context::configured_developer_instructions_sections(
                projected_instructions
                    .as_deref()
                    .filter(|instructions| !instructions.is_empty()),
            );

        // A lone removal marker is injected only when history still shows the slot
        // present; otherwise it retracts nothing. Fragment digests still include
        // it, which keeps change detection on later turns exact.
        if !crate::stable_context::is_redundant_retraction(
            &configured_developer_instructions,
            &retractable,
        ) {
            developer_sections.extend(configured_developer_instructions.iter().cloned());
        }
        stable_developer_sections.extend(configured_developer_instructions.iter().cloned());

        // No root-orchestration developer block: every clause it carried is
        // already stated once by the base instructions (batching and dependency
        // sequencing, shared-state serialization, resuming yielded commands,
        // caller updates without unrelated refactors, validation reuse, scoped
        // clippy) or by the exec tool description that the model reads while
        // authoring the call. A second, differently worded copy at a different
        // authority level is work the model has to redo every generation.
        if self.features.enabled(Feature::Personality) {
            let rendered_personality = turn_context
                .personality
                .and_then(|personality| {
                    crate::context_manager::updates::personality_message_for(
                        &turn_context.model_info,
                        personality,
                    )
                })
                .map(|message| PersonalitySpecInstructions::new(message).render());
            // Catalog text can change under the same model slug and personality.
            // Track effective text, not a one-time reset, in the accepted receipt.
            stable_developer_sections.extend(rendered_personality.iter().cloned());
            if let Some(personality_message) = rendered_personality.or_else(|| {
                crate::context_manager::updates::build_personality_update_item(
                    represented_context,
                    turn_context,
                    true,
                )
            }) {
                developer_sections.push(personality_message);
            }
        }
        let mut skill_catalog_present = false;
        // An empty host catalog does not mean executor or orchestrator skills
        // are unavailable. Shared usage guidance follows the model/config gates.
        let skill_usage_present = turn_context.config.include_skill_instructions
            && turn_context.model_info.include_skills_usage_instructions;
        if skill_usage_present {
            let skills_usage = SkillsUsageInstructions.render();
            developer_sections.push(skills_usage.clone());
            stable_developer_sections.push(skills_usage);
        }
        let mut skill_source_unavailable = turn_context.config.include_skill_instructions
            && !turn_context
                .turn_skills
                .snapshot
                .outcome()
                .errors
                .is_empty();
        if turn_context.config.include_skill_instructions {
            let available_skills = turn_context.turn_skills.snapshot.available_skills(
                default_skill_metadata_budget(turn_context.model_info.resolved_context_window()),
                if estimate {
                    SkillRenderSideEffects::None
                } else {
                    SkillRenderSideEffects::ThreadStart {
                        session_telemetry: &self.services.session_telemetry,
                    }
                },
            );
            if available_skills.is_none()
                && !turn_context
                    .turn_skills
                    .snapshot
                    .outcome()
                    .allowed_skills_for_implicit_invocation()
                    .is_empty()
            {
                // A rendering-budget omission is not authoritative source removal.
                skill_source_unavailable = true;
            }
            if let Some(available_skills) = available_skills {
                skill_catalog_present = true;
                let (skills_instructions, unlisted) =
                    AvailableSkillsInstructions::with_omission_count(&available_skills);
                let warning_message = if unlisted > 0 {
                    Some(format!(
                        "The names-only skills index omitted {unlisted} entries. Use skill:catalog for the discovered host catalog."
                    ))
                } else {
                    available_skills.warning_message.clone()
                };
                if !estimate && let Some(warning_message) = warning_message {
                    self.send_event_raw(Event {
                        id: String::new(),
                        msg: EventMsg::Warning(WarningEvent {
                            message: warning_message,
                        }),
                    })
                    .await;
                }
                let skills_instructions = skills_instructions.render();
                host_skill_catalog.push(skills_instructions.clone());
                stable_contextual_user_sections.push(skills_instructions);
            }
        }
        let mut extension_context_budget = ModelContextBudget::default();
        for (present, unavailable, removal) in [
            (
                skill_catalog_present,
                skill_source_unavailable,
                crate::stable_context::SKILL_CATALOG_REMOVED,
            ),
            (
                skill_usage_present,
                false,
                crate::stable_context::SKILL_USAGE_REMOVED,
            ),
        ] {
            if !present && !unavailable {
                stable_developer_sections.push(removal.to_string());
                if retractable.contains(&removal) {
                    runtime_developer_sections.push(removal.to_string());
                }
            }
        }
        let mut contributions = Vec::new();
        let mut unavailable_items = Vec::new();
        let retained_history = self.clone_history().await;
        let disabled_builtin_items = crate::stable_context::disabled_builtin_retractions(
            retained_history.raw_items(),
            turn_context.config.include_permissions_instructions,
            turn_context.config.include_environment_context,
            self.features.enabled(Feature::Personality),
        );
        let fallback_context = if represented_digests.is_none() {
            let state = self.state.lock().await;
            state
                .pending_context_baseline()
                .map(|candidate| candidate.turn_context_item)
                .or_else(|| state.reference_context_item())
        } else {
            None
        };
        let retention_digests = represented_digests.or_else(|| {
            fallback_context
                .as_ref()
                .and_then(|context| context.context_provenance.as_ref())
                .map(|provenance| provenance.fragment_digests.as_slice())
        });
        let mut retained_contributions = Vec::new();
        let (thread, turn) = if estimate {
            // Estimates are read-only by contract; poll both deadlines together.
            // Contribution methods can share mutable extension state and retain
            // their historical thread-before-turn ordering below.
            tokio::join!(
                self.poll_thread_context_contributors(true),
                self.poll_turn_context_contributors(turn_context, true),
            )
        } else {
            let thread = self.poll_thread_context_contributors(false).await;
            let turn = self.poll_turn_context_contributors(turn_context, false).await;
            (thread, turn)
        };
        for (scope, batches) in [("thread", thread), ("turn", turn)] {
            for (producer, batch) in batches.into_iter().enumerate() {
                let prefix = format!("turn-contributor:{scope}:{producer}:");
                let Some(batch) = batch else {
                    let retained_before = retained_contributions.len();
                    for digest in retention_digests
                        .into_iter()
                        .flatten()
                        .filter(|digest| digest.key.starts_with(&prefix))
                    {
                        let Some(index) = digest
                            .key
                            .rsplit(':')
                            .next()
                            .and_then(|index| index.parse::<usize>().ok())
                        else {
                            continue;
                        };
                        let marker = format!("<turn_context_contribution index=\"{index}\">");
                        let retained = retained_history
                            .raw_items()
                            .iter()
                            .rev()
                            .filter(|item| {
                                crate::stable_context::is_trusted_stable_context_item(item)
                                    && (scope == "thread"
                                        || item.turn_id() == Some(turn_context.sub_id.as_str()))
                            })
                            .find_map(|item| {
                                let ResponseItem::Message { role, content, .. } = item else {
                                    return None;
                                };
                                let slot = match role.as_str() {
                                    "developer" => PromptSlot::SeparateDeveloper,
                                    "user" => PromptSlot::ContextualUser,
                                    _ => return None,
                                };
                                content.iter().find_map(|part| match part {
                                    codex_protocol::models::ContentItem::InputText { text }
                                        if text.starts_with(&marker)
                                            && digest_context_fragments(
                                                &Self::build_context_contribution_items_from_rendered_fragments(
                                                    vec![(slot, text.clone())],
                                                ),
                                            )[0].digest == digest.digest =>
                                    {
                                        Some((slot, text.clone()))
                                    }
                                    _ => None,
                                })
                            });
                        let (slot, text) = retained.unwrap_or_else(|| (PromptSlot::SeparateDeveloper,
                            crate::stable_context::turn_contribution_text(index,
                                "Source temporarily unavailable and its prior body is no longer retained. This is not successful deletion; do not infer the missing instructions.")));
                        retained_contributions.push((digest.key.clone(), slot, text));
                    }
                    if retained_contributions.len() == retained_before {
                        unavailable_items.push((PromptSlot::SeparateDeveloper, format!(
                            "Context contributor {scope}:{producer} is temporarily unavailable, not authoritatively empty. No accepted same-scope contribution is retained."
                        )));
                    }
                    continue;
                };
                for (fragment_index, fragment) in batch.into_iter().enumerate() {
                    // Pair registration and source-local positions before admission.
                    let index =
                        context_contribution_index(producer, fragment_index, scope == "thread");
                    contributions.push((format!("{prefix}{index}"), index, fragment));
                }
            }
        }
        contributions
            .sort_by_key(|(_, _, fragment)| fragment.slot() != PromptSlot::DeveloperPolicy);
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
                Some(index),
            );
            let admitted = if admitted.is_none()
                && (policy
                    || retention_digests
                        .into_iter()
                        .flatten()
                        .any(|digest| digest.key == key))
            {
                let recovery = if estimate {
                    "Exact recovery is established at admission.".to_string()
                } else {
                    match self.retain_context_source(if policy { "extension_policy" } else { "extension_context" }, serde_json::json!([
                        {"role":if fragment.slot() == PromptSlot::ContextualUser { "user" } else { "developer" },
                         "producer":key, "text":fragment.text()}
                    ])).await {
                        Ok(recovery) => recovery.to_string(),
                        Err(error) => format!("Recovery unavailable: {error}"),
                    }
                };
                let notice = if policy {
                    format!(
                        "Required policy INCOMPLETE: no policy excerpt was admitted. Do not proceed with actions requiring it until recovered in full. {recovery}"
                    )
                } else {
                    format!(
                        "Context contribution INCOMPLETE: the producer still returned this source, but its body exceeded the admission budget. This is not a source removal. Recover it before relying on its contents. {recovery}"
                    )
                };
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
                    PermissionsInstructions::from_permission_profile(
                        &turn_context.permission_profile,
                        turn_context.approval_policy.value(),
                        ApprovalPromptContext::new(
                            turn_context
                                .model_info
                                .model_messages
                                .as_ref()
                                .and_then(|messages| messages.approvals.as_ref()),
                        ),
                        self.services.exec_policy.current().as_ref(),
                        turn_context.cwd(),
                    )
                    .render()
                });
        let mut fragment_digests = digest_context_fragments(&stable_items);
        fragment_digests.push(ContextFragmentDigest {
            key: "builtin-inclusion".into(),
            digest: hex::encode(Sha256::digest([
                u8::from(turn_context.config.include_permissions_instructions),
                u8::from(turn_context.config.include_environment_context),
            ])),
        });
        if let Some(permissions) = rendered_permissions.as_ref()
            && let Some(item) = crate::context_manager::updates::build_developer_update_item(vec![
                permissions.clone(),
            ])
        {
            let mut digest = digest_context_fragments(&[item]).remove(0);
            digest.key = "rendered-permissions".to_string();
            fragment_digests.push(digest);
        }
        fragment_digests.extend(
            rendered_turn_context_fragments
                .iter()
                .map(|(key, slot, text)| {
                    let item = Self::build_context_contribution_items_from_rendered_fragments(
                        vec![(*slot, text.clone())],
                    );
                    let mut digest = digest_context_fragments(&item).remove(0);
                    digest.key = key.clone();
                    digest
                }),
        );
        // A timeout is not an authoritative empty snapshot. Keep the exact
        // earlier source identities so it cannot revoke or rename its neighbors.
        // Only exact same-scope retained bodies count as delivered; a digest alone
        // must never assert that an absent instruction survived replacement.
        fragment_digests.sort_by(|a, b| a.key.cmp(&b.key));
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
                    .filter(|digest| !digest.key.starts_with("turn-contributor:"))
                    .eq(fragment_digests
                        .iter()
                        .filter(|digest| !digest.key.starts_with("turn-contributor:")))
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

        // A stable guidance change still appends to the retained history; it
        // does not bootstrap world state again. Only the cold or replacement
        // path needs an independent full render.
        let accepted_world_state = represented_context
            .is_some()
            .then(|| retained_history.world_state_baseline())
            .flatten();
        let (world_state_fragments, delivered_world_state_snapshot, world_state_delta_items) =
            if let Some(previous) = staged_world_state.or(accepted_world_state.as_ref()) {
                let (fragments, snapshot) = world_state.render_history_diff_with_snapshot(
                    Some(previous),
                    retained_history.raw_items(),
                );
                (
                    Vec::new(),
                    snapshot,
                    crate::context_manager::updates::merge_contextual_fragments(fragments),
                )
            } else {
                let (fragments, snapshot) =
                    world_state.render_full_with_snapshot(retained_history.raw_items());
                (fragments, snapshot, Vec::new())
            };
        use crate::context::world_state::{
            AgentsMdState, AppsInstructionsState, EnvironmentTimeState, PluginsInstructionsState,
            WorldStateSection,
        };
        let mut world_state_items = Vec::new();
        let mut environment_time = Vec::new();
        for (section, fragment) in world_state_fragments {
            // Only known guidance belongs in the reusable startup messages.
            // The AGENTS.md producer can also emit live developer observations,
            // which are distinct from its user-role instruction body.
            let sections = match (section, fragment.role()) {
                (AgentsMdState::ID, "user") => &mut contextual_user_sections,
                (AppsInstructionsState::ID | PluginsInstructionsState::ID, "developer") => {
                    &mut developer_sections
                }
                (EnvironmentTimeState::ID, "user") => &mut environment_time,
                _ => {
                    // Preserve the order and authority of admitted observations,
                    // including extension withdrawals before lower-role replacements.
                    world_state_items.push(fragment.into_boxed_response_item());
                    continue;
                }
            };
            if let ResponseItem::Message { content, .. } = fragment.into_boxed_response_item() {
                sections.extend(content.into_iter().filter_map(|part| match part {
                    codex_protocol::models::ContentItem::InputText { text } => Some(text),
                    _ => None,
                }));
            }
        }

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

        // Catalog membership can change independently of project instructions.
        // Keep the exact contextual-user catalog before the task, but outside
        // the reusable message carrying repository guidance.
        items.extend(crate::context_manager::updates::build_contextual_user_message(
            host_skill_catalog,
        ));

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
