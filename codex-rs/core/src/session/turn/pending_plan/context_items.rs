//! Build the bounded skill, plugin and extension context for a pending turn.

use std::sync::Arc;

use codex_async_utils::OrCancelExt;
use codex_context_fragments::ModelContextBudget;
use codex_context_fragments::RenderedContextFragment;
use codex_core_plugins::PluginLoadOutcome;
use codex_core_plugins::PluginsConfigInput;
use codex_core_plugins::RecommendedPluginCandidatesInput;
use codex_core_skills::injection::InjectedHostSkillPrompts;
use codex_extension_api::TurnInputContext;
use codex_extension_api::TurnInputEnvironment;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::user_input::UserInput;
use codex_tools::DiscoverablePluginInfo;
use futures::StreamExt;
use futures::stream::FuturesOrdered;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::context::ContextualUserFragment;
use crate::context::RecommendedPluginsInstructions;
use crate::session::EXTENSION_CONTEXT_CONTRIBUTOR_TIMEOUT;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;

fn contains_task_term(task: &str, term: &str) -> bool {
    if term.is_empty() {
        return false;
    }

    task.match_indices(term).any(|(start, matched)| {
        let end = start + matched.len();
        let starts_at_boundary = task[..start]
            .chars()
            .next_back()
            .is_none_or(|character| !character.is_alphanumeric());
        let ends_at_boundary = task[end..]
            .chars()
            .next()
            .is_none_or(|character| !character.is_alphanumeric());
        starts_at_boundary && ends_at_boundary
    })
}

fn task_relevant_recommended_plugins(
    user_input: &[ContentItem],
    candidates: Vec<DiscoverablePluginInfo>,
) -> Vec<DiscoverablePluginInfo> {
    let task = user_input
        .iter()
        .filter_map(|item| match item {
            ContentItem::InputText { text } => Some(text.as_str()),
            ContentItem::InputImage { .. }
            | ContentItem::OutputText { .. }
            | ContentItem::Refusal { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase();
    if task.is_empty() {
        return Vec::new();
    }

    // Only named candidates belong in stable context. Broad discovery belongs
    // to tool_search; incidental words in coding tasks must not pin the catalog.
    candidates
        .into_iter()
        .filter(|candidate| {
            contains_task_term(&task, &candidate.name().to_lowercase())
                || contains_task_term(&task, &candidate.id().to_lowercase())
        })
        .collect()
}

pub(super) async fn build_recommended_plugin_items(
    sess: &Session,
    turn_context: &TurnContext,
    plugins_config: &PluginsConfigInput,
    loaded_plugins: &PluginLoadOutcome,
    user_input: &[ContentItem],
) -> Vec<ResponseItem> {
    let auth = sess.services.auth_manager.auth().await;
    let Some(candidates) = sess
        .services
        .plugins_manager
        .cached_recommended_plugin_candidates_for_config(RecommendedPluginCandidatesInput {
            plugins_config,
            loaded_plugins,
            auth: auth.as_ref(),
            disabled_tools: &turn_context.config.tool_suggest.disabled_tools,
            app_server_client_name: turn_context.app_server_client_name.as_deref(),
        })
    else {
        return Vec::new();
    };
    let candidates = task_relevant_recommended_plugins(
        user_input, candidates,
    );
    RecommendedPluginsInstructions::from_plugins(candidates)
        .map(ContextualUserFragment::into)
        .into_iter()
        .collect()
}

pub(super) fn build_bounded_skill_context_items<'a>(
    skill_fragments: impl IntoIterator<Item = &'a codex_core_skills::injection::SkillInjection>,
) -> Vec<ResponseItem> {
    let fragments = skill_fragments.into_iter().map(|skill| {
        // An undelivered replacement does not carry revision authority.
        let notice = codex_core_skills::injection::SkillInjection {
            source_id: None,
            name: skill.name.clone(),
            path: skill.path.clone(),
            scope: skill.scope,
            contents: "INCOMPLETE MODEL DELIVERY: instructions were loaded by the host but not delivered. Before using this selected skill, use read_file with the exact path above to read the complete instructions. Do not infer permission from an excerpt.".to_owned(),
        }.render();
        // The raw body length is a lower bound on full rendered length.
        let short = (skill.contents.len() <= notice.len()).then(|| skill.render());
        (skill, notice, short)
    }).collect::<Vec<_>>();
    let mut budget = ModelContextBudget::default();
    // Reserve the least expensive intact representation for every skill first.
    // Even when these do not fit, exact recovery identities must not be cut.
    let reserved = fragments.iter().fold(0usize, |sum, (_, notice, short)| {
        sum.saturating_add(short.as_ref().map_or(notice.len(), |full| full.len().min(notice.len())))
    });
    if !budget.try_take_bytes(reserved) {
        budget = ModelContextBudget::new(0);
    }
    fragments
        .into_iter()
        .map(|(fragment, notice, short)| {
            let (complete, text) = if fragment.contents.len() > notice.len().saturating_add(budget.remaining_bytes()) {
                (false, notice)
            } else {
                let full = short.unwrap_or_else(|| fragment.render());
                if budget.try_take_bytes(full.len().saturating_sub(notice.len())) {
                    (true, full)
                } else {
                    (false, notice)
                }
            };
            let mut item: ResponseItem = ContextualUserFragment::into(
                RenderedContextFragment::new(fragment.role(), text),
            );
            if complete
                && let Some(revision) = fragment.revision_identity()
                && let ResponseItem::Message { id, .. } = &mut item
            {
                *id = Some(revision.message_id());
            }
            item
        })
        .collect()
}

#[tracing::instrument(target = "codex_core::session::turn",
    level = "trace",
    skip_all,
    fields(user_input_count = user_input.len())
)]
pub(super) async fn build_extension_turn_input_items(
    sess: &Arc<Session>,
    step_context: &StepContext,
    user_input: &[UserInput],
    cancellation_token: &CancellationToken,
) -> CodexResult<Vec<ResponseItem>> {
    let turn_context = step_context.turn.as_ref();
    let contributors = sess.services.extensions.turn_input_contributors().to_vec();
    if contributors.is_empty() {
        return Ok(Vec::new());
    }

    let local_environment = step_context.environments.primary().map(|environment| {
        TurnInputEnvironment {
            environment_id: environment.environment_id.clone(),
            cwd: environment.native_cwd().clone(),
            file_system_sandbox: codex_file_system::FileSystemSandboxContext::default(),
        }
    });

    let turn_id = turn_context.sub_id.to_string();
    let user_input = user_input.to_vec();
    let bound_selected_capability_roots = step_context.selected_capability_roots.clone();
    let ready_selected_capability_roots = step_context
        .selected_capability_roots
        .iter()
        .map(|root| root.selected_root().clone())
        .collect();

    let deadline = tokio::time::Instant::now() + EXTENSION_CONTEXT_CONTRIBUTOR_TIMEOUT;
    let input = TurnInputContext {
        contribution_deadline: deadline.into_std(),
        turn_id,
        user_input,
        local_environment,
        bound_selected_capability_roots,
        ready_selected_capability_roots,
        selected_capability_roots_complete: sess.services.selected_capability_roots.iter().all(
            |selected| step_context.selected_capability_roots.iter().any(
                |ready| ready.selected_root() == selected,
            ),
        ),
    };

    // Contributors are independent read-only DAG leaves. FuturesOrdered polls
    // them concurrently while preserving registration order in the result.
    let mut pending = FuturesOrdered::new();
    let session_extension_data = &sess.services.session_extension_data;
    let thread_extension_data = &sess.services.thread_extension_data;
    let turn_extension_data = turn_context.extension_data.as_ref();
    for (contributor_index, contributor) in contributors.into_iter().enumerate() {
        let input = &input;
        pending.push_back(async move {
            let contribution = contributor
                .contribute(
                    input,
                    session_extension_data,
                    thread_extension_data,
                    turn_extension_data,
                )
                .or_cancel(cancellation_token);
            match tokio::time::timeout_at(deadline, contribution).await {
                Ok(result) => result,
                Err(_) => {
                    warn!(target: "codex_core::session::turn",
                        contributor_index,
                        scope = "turn_input",
                        timeout = ?EXTENSION_CONTEXT_CONTRIBUTOR_TIMEOUT,
                        "extension turn-input contributor timed out; omitting its fragments"
                    );
                    Ok(Vec::new())
                }
            }
        });
    }
    let mut fragments = Vec::new();
    while let Some(contributed_fragments) = pending.next().await {
        let contributed_fragments = contributed_fragments?;
        fragments.extend(
            contributed_fragments
                .into_iter()
                .map(|fragment| (fragment.role(), fragment.render())),
        );
    }
    let mut budget = ModelContextBudget::default();
    let mut items = Vec::new();
    let total = fragments.iter().map(|(_, text)| text.len()).sum::<usize>();
    let notice = if total > budget.remaining_bytes() {
        let recovery = sess
            .retain_context_source(
                "selected_extension_instructions",
                serde_json::json!(
                    fragments
                        .iter()
                        .map(|(role, text)| serde_json::json!({"role":role,"text":text}))
                        .collect::<Vec<_>>()
                ),
            )
            .await?;
        let text = format!(
            "Selected extension instructions: INCOMPLETE MODEL DELIVERY. Whole fragments follow where admitted; others (including producer recovery notices) remain in this exact directory. Recover /items before using selected capabilities. Loading is not delivery; recovered entries retain their recorded authority. {recovery}"
        );
        budget.try_take(&text);
        Some(ContextualUserFragment::into(RenderedContextFragment::new(
            "developer",
            text,
        )))
    } else {
        None
    };
    for (role, text) in fragments {
        if budget.try_take(&text) {
            items.push(ContextualUserFragment::into(RenderedContextFragment::new(
                role, text,
            )));
        }
    }
    items.extend(notice);
    if let Some(selected) = turn_context
        .extension_data
        .get::<InjectedHostSkillPrompts>()
    {
        let mut selected = (*selected).clone();
        selected.retain_admitted_items(&items);
        if selected.selection_incomplete() {
            items.push(ContextualUserFragment::into(RenderedContextFragment::new(
                "developer",
                "Selected skill resolution is incomplete. No selected skill instructions from this attempt were admitted. Do not substitute a host-only match for an unresolved or ambiguous merged selection; discover and read the intended source before following it.".to_string(),
            )));
        }
        for item in &mut items {
            let ResponseItem::Message { id, role, content, .. } = item else {
                continue;
            };
            let [ContentItem::InputText { text }] = content.as_slice() else {
                continue;
            };
            if let Some(revision) = selected.host_instruction_revision(role, text) {
                *id = Some(revision.message_id());
            }
        }
        turn_context.extension_data.insert(selected);
    }
    Ok(items)
}
