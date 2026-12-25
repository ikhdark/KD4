//! Owns the plugin recommendations a pending turn adds to its context.

use codex_core_plugins::PluginLoadOutcome;
use codex_core_plugins::PluginsConfigInput;
use codex_core_plugins::RecommendedPluginCandidatesInput;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_tools::DiscoverablePluginInfo;

use crate::context::ContextualUserFragment;
use crate::context::RecommendedPluginsInstructions;
use crate::session::session::Session;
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
