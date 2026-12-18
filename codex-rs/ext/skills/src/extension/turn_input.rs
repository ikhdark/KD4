use std::time::Duration;

use codex_core_skills::HostSkillsSnapshot;
use codex_core_skills::injection::InjectedHostSkillPrompts;
use codex_extension_api::ContextualUserFragment;
use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::TurnInputContext;
use codex_extension_api::TurnInputContributor;
use futures::StreamExt;

use super::SkillsExtension;
use super::TURN_INPUT_CATALOG_SETTLEMENT_MARGIN;
use super::current_local_sandbox;
use super::executor_catalog_settlement_deadline;
use crate::catalog::SkillSourceKind;
use crate::fragments::SkillInstructions;
use crate::provider::SkillListQuery;
use crate::render::MAX_SELECTED_PROMPT_BYTES;
use crate::render::PreparedSkillPrompt;
use crate::render::main_prompt_fragment;
use crate::render::minimum_selected_prompt_bytes;
use crate::render::recovery_aware_budgets;
use crate::selection::SkillMentions;
use crate::state::ExecutorSkillPlanningReads;
use crate::state::SkillsThreadState;

impl<C> TurnInputContributor for SkillsExtension<C>
where
    C: Send + Sync + 'static,
{
    fn contribute<'a>(
        &'a self,
        input: &'a TurnInputContext,
        _session_store: &'a ExtensionData,
        thread_store: &'a ExtensionData,
        turn_store: &'a ExtensionData,
    ) -> ExtensionFuture<'a, Vec<Box<dyn ContextualUserFragment + Send>>> {
        let thread_state = thread_store.get::<SkillsThreadState>();
        if thread_state.is_some() {
            // Claim ownership synchronously, even if the shared deadline expires before
            // this future is first polled. Every replan starts without stale bodies/errors.
            turn_store.insert(InjectedHostSkillPrompts::pending_selection());
            let _ = turn_store.remove::<codex_core_skills::injection::UnresolvedSkillSelections>();
        }
        Box::pin(async move {
            let Some(thread_state) = thread_state else {
                return Vec::new();
            };

            let mentions = SkillMentions::collect(&input.user_input);
            if mentions.is_empty() {
                turn_store.insert(InjectedHostSkillPrompts::default());
                return Vec::new();
            }

            let config = thread_state.config();
            let host_snapshot = turn_store.get::<HostSkillsSnapshot>();
            let query = SkillListQuery {
                continuation: None,
                turn_id: input.turn_id.clone(),
                bound_executor_roots: Vec::new(),
                executor_roots: Vec::new(),
                local_file_system_sandbox: None,
                host_snapshot: host_snapshot.clone(),
                include_host_skills: true,
                include_bundled_skills: config.bundled_skills_enabled,
            };
            let settlement_deadline = executor_catalog_settlement_deadline(
                input.contribution_deadline,
                TURN_INPUT_CATALOG_SETTLEMENT_MARGIN,
            );
            let executor = async {
                if input.ready_selected_capability_roots.is_empty() {
                    return None;
                }
                Some(thread_state
                    .executor_catalog_snapshot(
                        &self.providers,
                        SkillListQuery {
                            continuation: None,
                            turn_id: input.turn_id.clone(),
                            bound_executor_roots: input.bound_selected_capability_roots.to_vec(),
                            executor_roots: input.ready_selected_capability_roots.clone(),
                            local_file_system_sandbox: input
                                .local_environment
                                .as_ref()
                                .and_then(current_local_sandbox)
                                .cloned(),
                            host_snapshot: None,
                            include_host_skills: false,
                            include_bundled_skills: config.bundled_skills_enabled,
                        },
                        settlement_deadline,
                    )
                    .await)
            };
            let (mut catalog, executor) = tokio::join!(
                self.providers.list_for_turn(query, Some(settlement_deadline)),
                executor,
            );
            let mut executor_settled = true;
            if let Some(executor) = executor {
                executor_settled = executor.all_roots_settled;
                catalog.extend(executor.catalog);
            }
            let complete = executor_settled
                && catalog.is_complete()
                && input.selected_capability_roots_complete;
            for warning in &catalog.warnings {
                self.emit_turn_warning(thread_store, turn_store, &input.turn_id, warning.clone());
            }

            let selected_entries = match mentions.resolve(&catalog, complete) {
                Ok((selected, warnings)) => {
                    for warning in warnings {
                        self.emit_turn_warning(thread_store, turn_store, &input.turn_id, warning);
                    }
                    selected
                }
                Err(unresolved) => {
                    turn_store.insert(codex_core_skills::injection::UnresolvedSkillSelections(unresolved));
                    return Vec::new();
                }
            };
            // Catalog publication is owned by thread context (custom),
            // host core, and executor World State. Only selected bodies belong here.
            let mut fragments: Vec<Box<dyn ContextualUserFragment + Send>> = Vec::new();

            let mut injected_host_skill_prompts = InjectedHostSkillPrompts::default();
            // Publish the authoritative merged selection even when it is empty:
            // core must not resolve ambiguous names from its host-only catalog.
            let mut unavailable = SkillInstructions {
                name: "Unavailable selected instructions".to_string(),
                path: String::new(),
                contents: "Some selected skills did not fit the instruction budget. Their instructions were not loaded. Use the skill catalog or filesystem locators to recover them before following them.".to_string(),
                source_scope: None,
            };
            // Charge the exact empty-fragment lower bound first. This cannot
            // rule out a short complete body merely because truncation would
            // need a larger recovery envelope.
            let envelope_costs = selected_entries.iter().map(|entry| {
                SkillInstructions::rendered_len_parts(
                    &entry.name, entry.main_prompt.as_str(), &[], entry.source_scope,
                )
            }).collect::<Vec<_>>();
            let reserve_notice = unavailable.rendered_len() + 640;
            let needs_preflight_omission = envelope_costs.iter().copied()
                .fold(0usize, usize::saturating_add) > MAX_SELECTED_PROMPT_BYTES;
            let mut minimum_remaining = if needs_preflight_omission {
                MAX_SELECTED_PROMPT_BYTES.saturating_sub(reserve_notice)
            } else {
                MAX_SELECTED_PROMPT_BYTES
            };
            let mut admitted_to_read = vec![false; selected_entries.len()];
            for (index, minimum) in envelope_costs.into_iter().enumerate() {
                if let Some(remaining) = minimum_remaining.checked_sub(minimum) {
                    admitted_to_read[index] = true;
                    minimum_remaining = remaining;
                }
            }
            let mut omitted_instructions = Vec::new();
            // Use unordered I/O completion and store results by selection priority.
            // Reads that cannot finish within this contribution do not erase their
            // siblings' completed results or leave detached work running.
            let mut selected_reads = Vec::with_capacity(selected_entries.len());
            selected_reads.resize_with(selected_entries.len(), || None);
            let planning_reads = turn_store.get_or_init(ExecutorSkillPlanningReads::default);
            {
                let reads = futures::stream::iter((0..selected_entries.len()).filter(|&index| admitted_to_read[index]))
                    .map(|index| {
                        let entry = &selected_entries[index];
                        let snapshot = host_snapshot.clone();
                        let state = &thread_state;
                        let planning_reads = &planning_reads;
                        async move {
                            (index, self.read_main_prompt(
                                entry,
                                snapshot,
                                input.local_environment.as_ref().and_then(current_local_sandbox),
                                state,
                                planning_reads,
                            ).await)
                        }
                    })
                    .buffer_unordered(4)
                    .take_until(tokio::time::sleep_until(executor_catalog_settlement_deadline(
                        input.contribution_deadline,
                        Duration::from_millis(25),
                    )));
                let mut reads = std::pin::pin!(reads);
                while let Some((index, read)) = reads.next().await {
                    selected_reads[index] = Some(read.map(|read| {
                        PreparedSkillPrompt::new(&read.contents)
                    }));
                }
            }
            let selected_reads = selected_reads.into_iter().map(|result| {
                result.unwrap_or_else(|| Err("Skill read did not complete before turn-input settlement.".to_string()))
            }).collect::<Vec<_>>();
            let complete_costs = selected_entries.iter().zip(&selected_reads).zip(&admitted_to_read).map(|((entry, read), admitted)| {
                if !*admitted {
                    return 0;
                }
                match read {
                    Ok(prompt) => prompt.complete_cost(entry),
                    Err(message) => {
                        let contents = format!("Instructions were not loaded. {message}");
                        SkillInstructions::rendered_len_parts(
                            &entry.name, entry.main_prompt.as_str(), &[&contents], entry.source_scope,
                        )
                    }
                }
            }).collect::<Vec<_>>();
            let over_budget = needs_preflight_omission
                || complete_costs.iter().copied().try_fold(0usize, usize::checked_add)
                    .is_none_or(|total| total > MAX_SELECTED_PROMPT_BYTES);
            let remaining_prompt_bytes = if over_budget {
                MAX_SELECTED_PROMPT_BYTES.saturating_sub(reserve_notice)
            } else {
                MAX_SELECTED_PROMPT_BYTES
            };
            let budgets = if over_budget {
                let minimum_costs = selected_entries.iter().zip(&selected_reads).zip(&complete_costs)
                    .map(|((entry, result), &complete_cost)| {
                        if complete_cost == 0 || result.is_err() {
                            complete_cost
                        } else {
                            complete_cost.min(minimum_selected_prompt_bytes(entry))
                        }
                    })
                    .collect::<Vec<_>>();
                recovery_aware_budgets(&complete_costs, &minimum_costs, remaining_prompt_bytes)
            } else {
                complete_costs
            };
            for (index, ((entry, read), budget)) in selected_entries.iter().zip(selected_reads).zip(budgets).enumerate() {
                let host_metadata = host_snapshot.as_ref().and_then(|snapshot| {
                    (entry.authority.kind == SkillSourceKind::Host)
                        .then(|| {
                            crate::provider::host_skill_metadata(snapshot, &entry.main_prompt)
                                .cloned()
                        })
                        .flatten()
                });
                if let Some(skill) = &host_metadata {
                    injected_host_skill_prompts.record_resolution(
                        skill.clone(),
                        Err(
                            "Selected skill was not admitted within the instruction budget"
                                .to_string(),
                        ),
                    );
                }
                // This extension owns the selected load, including its failure
                // and budget outcome. Legacy injection must not bypass it.
                if let Some(skill) = &host_metadata {
                    injected_host_skill_prompts.suppress_skill(skill);
                } else if entry.authority.kind == SkillSourceKind::Host
                    && entry.main_prompt.host_catalog_locator().is_none()
                {
                    injected_host_skill_prompts.suppress_path(entry.main_prompt.as_str());
                }
                if !admitted_to_read[index] {
                    omitted_instructions.push(entry);
                    continue;
                }
                match read {
                    Ok(read_result) => {
                        let Some((fragment, truncated)) =
                            main_prompt_fragment(read_result, entry, budget)
                        else {
                            self.emit_turn_warning(
                                thread_store,
                                turn_store,
                                &input.turn_id,
                                format!("Skill `{}` could not fit its complete recovery identity in the selected-instruction budget.", entry.name),
                            );
                            omitted_instructions.push(entry);
                            continue;
                        };
                        if truncated {
                            self.emit_turn_warning(
                                thread_store,
                                turn_store,
                                &input.turn_id,
                                format!(
                                    "Skill `{}` exceeded the main prompt context limit and was truncated.",
                                    entry.name
                                ),
                            );
                        }
                        if let Some(skill) = host_metadata {
                            injected_host_skill_prompts.record_host_instruction_fragment(
                                skill,
                                fragment.role(),
                                fragment.render(),
                                fragment.contents.clone(),
                                !truncated,
                            );
                        } else {
                            injected_host_skill_prompts.record_instruction_fragment(
                                fragment.role(),
                                fragment.render(),
                                fragment.contents.clone(),
                            );
                        }
                        fragments.push(Box::new(fragment));
                    }
                    Err(message) => {
                        if let Some(skill) = host_metadata {
                            injected_host_skill_prompts
                                .record_resolution(skill, Err(message.clone()));
                        }
                        self.emit_turn_warning(
                            thread_store,
                            turn_store,
                            &input.turn_id,
                            format!("Failed to load skill `{}`: {message}", entry.name),
                        );
                        let failure = SkillInstructions {
                            name: entry.name.clone(),
                            path: entry.main_prompt.as_str().to_string(),
                            contents: format!("Instructions were not loaded. {message}"),
                            source_scope: entry.source_scope,
                        };
                        if failure.rendered_len() <= budget {
                            fragments.push(Box::new(failure));
                        } else {
                            omitted_instructions.push(entry);
                        }
                    }
                }
            }

            if !omitted_instructions.is_empty() {
                unavailable.contents.push_str(&format!(" Omitted selections: {}.", omitted_instructions.len()));
                for entry in omitted_instructions.into_iter().take(8) {
                    let label = &entry.name[..entry.name.floor_char_boundary(entry.name.len().min(80))];
                    let prior_len = unavailable.contents.len();
                    unavailable.contents.push_str("\n- ");
                    unavailable.contents.extend(label.chars().filter(|ch| !ch.is_control()));
                    if unavailable.rendered_len() > reserve_notice {
                        unavailable.contents.truncate(prior_len);
                        break;
                    }
                }
                fragments.push(Box::new(unavailable));
            }
            if let Some(host_snapshot) = &host_snapshot {
                for entry in selected_entries
                    .iter()
                    .filter(|entry| entry.authority.kind != SkillSourceKind::Host)
                {
                    for host_skill in host_snapshot
                        .outcome()
                        .skills
                        .iter()
                        .filter(|host_skill| host_skill.name == entry.name)
                    {
                        injected_host_skill_prompts.suppress_skill(host_skill);
                    }
                }
            }

            turn_store.insert(injected_host_skill_prompts);

            fragments
        })
    }
}
