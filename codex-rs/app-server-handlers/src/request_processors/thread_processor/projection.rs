use codex_app_server_protocol_types::SessionSource as ApiSessionSource;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_protocol::protocol::GitInfo;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use crate::request_processors::AbsolutePathBuf;
use crate::request_processors::ApiGitInfo;
use crate::request_processors::CodexThread;
use crate::request_processors::EventMsg;
use crate::request_processors::PathBuf;
use crate::request_processors::RolloutItem;
use crate::request_processors::StoredThread;
use crate::request_processors::Thread;
use crate::request_processors::ThreadConfigSnapshot;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadStatus;
use crate::request_processors::path_utils;
use crate::request_processors::strip_user_message_prefix;
use crate::request_processors::warn;
use crate::request_processors::with_thread_spawn_agent_metadata;
use crate::request_processors::Turn;
use crate::request_processors::build_legacy_api_turns_from_rollout_items;
use crate::request_processors::resolve_thread_status;
use crate::request_processors::token_usage_replay::TokenUsageReplaySnapshot;

pub(super) fn set_thread_name_from_title(thread: &mut Thread, title: String) {
    if title.trim().is_empty() || thread.preview.trim() == title.trim() {
        return;
    }
    thread.name = Some(title);
}

fn project_git_info(info: GitInfo) -> ApiGitInfo {
    ApiGitInfo {
        sha: info.commit_hash.map(|sha| sha.0),
        branch: info.branch,
        origin_url: info.repository_url,
    }
}

pub(crate) fn thread_from_stored_thread(
    thread: StoredThread,
    fallback_cwd: &AbsolutePathBuf,
) -> (Thread, Option<codex_thread_store::StoredThreadHistory>) {
    let path = thread.rollout_path;
    let git_info = thread.git_info.map(project_git_info);
    let cwd = AbsolutePathBuf::relative_to_current_dir(path_utils::normalize_for_native_workdir(
        thread.cwd,
    ))
    .unwrap_or_else(|err| {
        warn!(target: "codex_app_server_handlers::request_processors::thread_processor", "failed to normalize thread cwd while reading stored thread: {err}");
        fallback_cwd.clone()
    });
    let source = with_thread_spawn_agent_metadata(
        thread.source,
        thread.agent_nickname.clone(),
        thread.agent_role.clone(),
    );
    let is_subagent = thread.parent_thread_id.is_some()
        || matches!(source, SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. }));
    let model = thread.model.filter(|model| is_subagent && !model.is_empty());
    let reasoning_effort = model.as_ref().map(|_| thread.reasoning_effort);
    let history = thread.history;
    let thread_id = thread.thread_id.to_string();
    let name = thread.name.map(|name| {
        let title = name.trim();
        if !title.is_empty() && thread.preview.trim() != title {
            title.to_string()
        } else {
            name
        }
    });
    let thread = Thread {
        project_id: thread.project_id,
        id: thread_id.clone(),
        extra: None,
        session_id: thread
            .session_id
            .map(|id| id.to_string())
            .unwrap_or(thread_id),
        forked_from_id: thread.forked_from_id.map(|id| id.to_string()),
        parent_thread_id: thread.parent_thread_id.map(|id| id.to_string()),
        preview: thread.preview,
        ephemeral: false,
        history_mode: codex_app_server_protocol_types::ThreadHistoryMode::Legacy,
        model,
        reasoning_effort,
        model_provider: thread.model_provider,
        created_at: thread.created_at.timestamp(),
        updated_at: thread.updated_at.timestamp(),
        recency_at: Some(thread.recency_at.timestamp()),
        status: ThreadStatus::NotLoaded,
        path,
        cwd,
        cli_version: thread.cli_version,
        agent_nickname: source.get_nickname(),
        agent_role: source.get_agent_role(),
        source: source.into(),
        thread_source: thread.thread_source,
        git_info,
        name,
        turns: Vec::new(),
    };
    (thread, history)
}

pub(in crate::request_processors) fn preview_from_rollout_items(items: &[RolloutItem]) -> String {
    items
        .iter()
        .find_map(|item| match item {
            RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) => match &event.item {
                codex_protocol::items::TurnItem::UserMessage(user) => Some(user.message()),
                _ => None,
            },
            RolloutItem::ResponseItem(item) => match codex_core::parse_turn_item(item) {
                Some(codex_protocol::items::TurnItem::UserMessage(user)) => Some(user.message()),
                _ => None,
            },
            _ => None,
        })
        .map(|preview| strip_user_message_prefix(preview.as_str()).to_string())
        .unwrap_or_default()
}

pub(super) fn is_spawned_subagent(thread: &Thread) -> bool {
    thread.parent_thread_id.is_some()
        || matches!(
            &thread.source,
            ApiSessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
        )
}

pub(crate) fn apply_live_subagent_model(thread: &mut Thread, config_snapshot: &ThreadConfigSnapshot) {
    if is_spawned_subagent(thread) {
        thread.model = Some(config_snapshot.model.clone());
        thread.reasoning_effort = Some(config_snapshot.reasoning_effort.clone());
    }
}

pub(super) fn build_thread_from_snapshot(
    thread_id: ThreadId,
    session_id: String,
    config_snapshot: &ThreadConfigSnapshot,
    path: Option<PathBuf>,
    loaded_thread: &CodexThread,
) -> Thread {
    let (created_at, updated_at) = loaded_thread.fallback_metadata_timestamps();
    let is_subagent = config_snapshot.parent_thread_id.is_some()
        || matches!(
            config_snapshot.session_source,
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
        );
    Thread {
        project_id: None,
        id: thread_id.to_string(),
        extra: None,
        session_id,
        forked_from_id: None,
        parent_thread_id: config_snapshot.parent_thread_id.map(|id| id.to_string()),
        preview: String::new(),
        ephemeral: false,
        history_mode: codex_app_server_protocol_types::ThreadHistoryMode::Legacy,
        model: is_subagent.then(|| config_snapshot.model.clone()),
        reasoning_effort: is_subagent.then(|| config_snapshot.reasoning_effort.clone()),
        model_provider: OPENAI_PROVIDER_ID.to_string(),
        created_at,
        updated_at,
        recency_at: Some(updated_at),
        status: ThreadStatus::NotLoaded,
        path,
        cwd: config_snapshot.cwd().clone(),
        cli_version: env!("CARGO_PKG_VERSION").to_string(),
        agent_nickname: config_snapshot.session_source.get_nickname(),
        agent_role: config_snapshot.session_source.get_agent_role(),
        source: config_snapshot.session_source.clone().into(),
        thread_source: config_snapshot.thread_source.clone(),
        git_info: loaded_thread
            .creation_git_info()
            .filter(|info| {
                info.commit_hash.is_some() || info.branch.is_some() || info.repository_url.is_some()
            })
            .cloned()
            .map(project_git_info),
        name: None,
        turns: Vec::new(),
    }
}

pub(super) fn build_thread_from_loaded_snapshot(
    thread_id: ThreadId,
    config_snapshot: &ThreadConfigSnapshot,
    loaded_thread: &CodexThread,
) -> Thread {
    build_thread_from_snapshot(
        thread_id,
        loaded_thread.session_configured().session_id.to_string(),
        config_snapshot,
        loaded_thread.rollout_path(),
        loaded_thread,
    )
}

pub(crate) fn populate_thread_turns_from_history(
    thread: &mut Thread,
    items: &[RolloutItem],
    active_turn: Option<&Turn>,
) -> std::result::Result<(), String> {
    codex_rollout::ensure_rollout_source_integrity(items).map_err(|error| error.to_string())?;
    let mut turns = build_legacy_api_turns_from_rollout_items(items);
    if let Some(active_turn) = active_turn {
        merge_turn_history_with_active_turn(&mut turns, active_turn.clone());
    }
    thread.turns = turns;
    Ok(())
}

pub(in crate::request_processors) fn populate_thread_turns_from_history_with_token_usage(
    thread: &mut Thread,
    items: &[RolloutItem],
) -> Option<TokenUsageReplaySnapshot> {
    let (turns, token_usage_replay) =
        crate::request_processors::token_usage_replay::build_turns_with_token_usage_replay(items);
    let token_usage_snapshot = token_usage_replay.into_snapshot(&turns);
    thread.turns = turns;
    token_usage_snapshot
}

pub(in crate::request_processors) fn merge_turn_history_with_active_turn(turns: &mut Vec<Turn>, active_turn: Turn) {
    turns.retain(|turn| turn.id != active_turn.id);
    turns.push(active_turn);
}

pub(in crate::request_processors) fn set_thread_status_and_interrupt_stale_turns(
    thread: &mut Thread,
    loaded_status: ThreadStatus,
    live_turn_id: Option<&str>,
) {
    let has_live_in_progress_turn = live_turn_id.is_some();
    let loaded_status = match loaded_status {
        ThreadStatus::Active { active_flags, .. }
            if !has_live_in_progress_turn && active_flags.is_empty() =>
        {
            ThreadStatus::Idle
        }
        status => status,
    };
    let status = resolve_thread_status(loaded_status, has_live_in_progress_turn);
    crate::request_processors::thread_processor::normalize_thread_turns_status(&mut thread.turns, live_turn_id);
    thread.status = status;
}
