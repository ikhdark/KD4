use std::time::Duration;
use std::time::Instant;

use chrono::DateTime;
use chrono::NaiveDateTime;
use chrono::Utc;
use codex_git_utils::RepositoryContext;
use codex_git_utils::discover_repository_context;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_protocol::ThreadId;
use codex_protocol::items::TurnItem;
use codex_protocol::items::UserMessageItem;
use codex_protocol::items::user_message_preview;
use codex_protocol::persisted_thread_settings::PersistedThreadSettings;
use codex_protocol::persisted_thread_settings::PersistedThreadSettingsReducer;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::GitInfo;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::strip_user_message_prefix;
use codex_state::RolloutProviderAttribution;
use codex_utils_absolute_path::AbsolutePathBuf;

use crate::CreateThreadParams;
use crate::GitInfoPatch;
use crate::ResumeThreadParams;
use crate::ThreadMetadataPatch;
use crate::types::ThreadGitInfoOrigin;
use crate::types::ThreadGitInfoOrigins;

const THREAD_UPDATED_AT_TOUCH_INTERVAL: Duration = Duration::from_secs(5);

/// Live-thread helper that derives metadata updates from appended rollout items.
///
/// Stores receive raw rollout items plus explicit metadata patches. This helper
/// keeps append-derived metadata observation in the live layer without owning persistence-policy
/// filtering or making `append_items` infer metadata inside a `ThreadStore` implementation.
pub(crate) struct ThreadMetadataSync {
    pub(crate) history_observation_uncertain: bool,
    // An ambiguous append needs one ordering fence, independently of the
    // metadata projection remaining stale until its recovery barrier.
    pub(crate) append_ordering_uncertain: bool,
    // Epoch of the durable witness committed before this owner published rollout
    // bytes that its indexed row does not cover yet. Settled only for that epoch.
    pub(crate) publication: Option<i64>,
    thread_id: ThreadId,
    preview_seen: bool,
    first_user_message_seen: bool,
    title_seen: bool,
    settings_reducer: PersistedThreadSettingsReducer,
    provider_attribution: RolloutProviderAttribution,
    explicit_settings: ThreadMetadataPatch,
    uncertain_live_git: Vec<(usize, serde_json::Value)>,
    pending_update: Option<ThreadMetadataPatch>,
    pending_update_generation: u64,
    last_touch_persisted_at: Option<Instant>,
    defer_create_update_until_history_exists: bool,
    defer_resume_update_until_append: bool,
}

pub(crate) struct PendingThreadMetadataPatch {
    pub(crate) patch: ThreadMetadataPatch,
    pub(crate) receipt: PendingThreadMetadataReceipt,
}

pub(crate) struct PendingThreadMetadataReceipt {
    generation: u64,
    touches_updated_at: bool,
}

impl ThreadMetadataSync {
    pub(crate) async fn collect_repository_context_for_create(
        params: &CreateThreadParams,
    ) -> Option<RepositoryContext> {
        let cwd = params.metadata.cwd.as_deref()?;
        discover_repository_context(cwd).await
    }

    pub(crate) fn git_info_from_repository_context(context: &RepositoryContext) -> GitInfo {
        context.git_info.clone()
    }

    pub(crate) fn for_create_with_git_info(
        params: &CreateThreadParams,
        git_info: Option<GitInfo>,
    ) -> Self {
        let created_at = Utc::now();
        let cwd = params.metadata.cwd.clone().unwrap_or_default();
        let mut update = ThreadMetadataPatch {
            model_provider: Some(OPENAI_PROVIDER_ID.to_string()),
            created_at: Some(created_at),
            updated_at: Some(created_at),
            source: Some(params.source.clone()),
            thread_source: Some(params.thread_source.clone()),
            agent_nickname: Some(params.source.get_nickname()),
            agent_role: Some(params.source.get_agent_role()),
            agent_path: Some(params.source.get_agent_path().map(Into::into)),
            cwd: Some(cwd.clone()),
            cli_version: Some(env!("CARGO_PKG_VERSION").to_string()),
            ..Default::default()
        };
        if let Some(git_info) = git_info {
            observe_git_info(&mut update, git_info, ThreadGitInfoOrigin::LiveObservation);
        }
        Self {
            thread_id: params.thread_id,
            history_observation_uncertain: false,
            append_ordering_uncertain: false,
            publication: None,
            preview_seen: false,
            first_user_message_seen: false,
            title_seen: false,
            settings_reducer: settings_reducer_from_persistence_metadata(&params.metadata),
            provider_attribution: RolloutProviderAttribution::default(),
            explicit_settings: ThreadMetadataPatch::default(),
            uncertain_live_git: Vec::new(),
            pending_update: Some(update),
            pending_update_generation: 1,
            last_touch_persisted_at: None,
            defer_create_update_until_history_exists: true,
            defer_resume_update_until_append: false,
        }
    }

    pub(crate) fn for_resume(params: &ResumeThreadParams) -> Self {
        Self {
            thread_id: params.thread_id,
            history_observation_uncertain: false,
            append_ordering_uncertain: false,
            publication: None,
            preview_seen: false,
            first_user_message_seen: false,
            title_seen: false,
            settings_reducer: settings_reducer_from_persistence_metadata(&params.metadata),
            provider_attribution: RolloutProviderAttribution::default(),
            explicit_settings: ThreadMetadataPatch::default(),
            uncertain_live_git: Vec::new(),
            pending_update: None,
            pending_update_generation: 0,
            last_touch_persisted_at: None,
            defer_create_update_until_history_exists: false,
            defer_resume_update_until_append: false,
        }
    }

    pub(crate) fn record_resume_history(&mut self, history: &[RolloutItem]) {
        let update = self.observe_resume_history(history);
        self.merge_pending_update(update);
        self.defer_resume_update_until_append = self.pending_update.is_some();
    }

    pub(crate) fn take_pending_update(&self) -> Option<PendingThreadMetadataPatch> {
        self.pending_update.as_ref().map(|patch| PendingThreadMetadataPatch {
            patch: patch.clone(),
            receipt: PendingThreadMetadataReceipt {
                generation: self.pending_update_generation,
                touches_updated_at: patch.updated_at.is_some(),
            },
        })
    }

    pub(crate) fn take_pending_update_for_existing_history(
        &self,
    ) -> Option<PendingThreadMetadataPatch> {
        if !self.can_update_existing_history() {
            return None;
        }
        self.take_pending_update()
    }

    /// A routine barrier coalesces touches but never delays substantive metadata.
    /// Forced settlement still uses the latest retained touch.
    pub(crate) fn take_due_pending_update(&self) -> Option<PendingThreadMetadataPatch> {
        let patch = self.pending_update.as_ref()?;
        if patch.updated_at.is_some()
            && !update_has_metadata_facts(patch)
            && self
                .last_touch_persisted_at
                .is_some_and(|last_touch| last_touch.elapsed() < THREAD_UPDATED_AT_TOUCH_INTERVAL)
        {
            return None;
        }
        self.take_pending_update()
    }

    pub(crate) fn take_due_pending_update_for_existing_history(
        &self,
    ) -> Option<PendingThreadMetadataPatch> {
        if !self.can_update_existing_history() {
            return None;
        }
        self.take_due_pending_update()
    }

    fn can_update_existing_history(&self) -> bool {
        !self.defer_create_update_until_history_exists && !self.defer_resume_update_until_append
    }

    /// A created thread has no indexed row yet, so even its header is a rollout
    /// prefix that the index does not cover until the first metadata barrier.
    pub(crate) fn may_publish_header(&self) -> bool {
        self.defer_create_update_until_history_exists
    }

    /// Whether the index already reflects everything this owner accepted. A bare
    /// `updated_at` touch is coalesced by design and never makes it stale.
    pub(crate) fn index_settled(&self) -> bool {
        !self.history_observation_uncertain
            && !self.append_ordering_uncertain
            && self
                .pending_update
                .as_ref()
                .is_none_or(|update| !update_has_metadata_facts(update))
    }

    /// Whether publishing `items` can run the rollout ahead of the indexed row
    /// while no witness of this owner covers the gap yet.
    pub(crate) fn needs_publication_witness(&self, items: &[RolloutItem]) -> bool {
        self.publication.is_none()
            && (self.may_publish_header()
                || !self.index_settled()
                || items
                    .iter()
                    .any(codex_state::rollout_item_affects_thread_metadata))
    }

    pub(crate) fn mark_pending_update_applied(&mut self, receipt: PendingThreadMetadataReceipt) {
        if self.pending_update_generation == receipt.generation {
            self.pending_update = None;
        }
        if receipt.touches_updated_at {
            self.last_touch_persisted_at = Some(Instant::now());
        }
    }

    pub(crate) fn observe_recovered_history(&mut self, items: &[RolloutItem]) {
        // A prefix replay can reconstruct reducer state, but historical
        // settings must not supersede an acknowledged explicit metadata edit.
        let explicit = std::mem::take(&mut self.explicit_settings);
        let previous = self.pending_update.clone().unwrap_or_default();
        self.observe_appended_items(items, ThreadGitInfoOrigin::HistoricalFill);
        if let Some(pending) = &mut self.pending_update {
            macro_rules! preserve_explicit_fields {
                ($($field:ident),* $(,)?) => { $(if explicit.$field.is_some() {
                    pending.$field = previous.$field;
                })* };
            }
            preserve_explicit_fields!(model, reasoning_effort, cwd, approval_mode, permission_profile);
        }
        self.explicit_settings = explicit;
        let candidates = std::mem::take(&mut self.uncertain_live_git);
        if candidates.is_empty() {
            return;
        }
        // Compare only post-boundary occurrences, in canonical order. Recovery
        // must not promote older Git facts or replay the original append.
        let start = candidates.iter().map(|(start, _)| *start).min().unwrap_or(items.len());
        let mut used = vec![false; candidates.len()];
        for (index, item) in items.iter().enumerate().skip(start) {
            let RolloutItem::SessionMeta(line) = item else { continue };
            if line.meta.id != self.thread_id || line.git.is_none() {
                continue;
            }
            let Ok(encoded) = serde_json::to_value(line) else { continue };
            if let Some(index) = candidates.iter().enumerate().position(|(candidate, (start, value))| {
                !used[candidate] && index >= *start && value == &encoded
            }) {
                used[index] = true;
                self.record_accepted_git_observation(std::slice::from_ref(item));
            }
        }
    }

    pub(crate) fn note_live_git_attempt(&mut self, boundary: usize, candidates: Vec<serde_json::Value>) {
        self.uncertain_live_git.extend(candidates.into_iter().map(|candidate| (boundary, candidate)));
    }

    pub(crate) fn clear_live_git_attempts(&mut self) {
        self.uncertain_live_git.clear();
    }

    // A known accepted append can supply fresh Git even when an older ambiguous
    // append prevents us from applying the rest of its metadata until recovery.
    pub(crate) fn record_accepted_git_observation(&mut self, items: &[RolloutItem]) {
        let mut update = ThreadMetadataPatch::default();
        for item in items {
            if let RolloutItem::SessionMeta(meta_line) = item
                && meta_line.meta.id == self.thread_id
                && let Some(git_info) = meta_line.git.clone()
            {
                observe_git_info(&mut update, git_info, ThreadGitInfoOrigin::LiveObservation);
            }
        }
        if update.git_info.is_some() {
            self.merge_pending_update(Some(update));
        }
    }

    pub(crate) fn observe_appended_items(
        &mut self,
        items: &[RolloutItem],
        git_origin: ThreadGitInfoOrigin,
    ) {
        self.defer_create_update_until_history_exists = false;
        self.defer_resume_update_until_append = false;
        let affects_metadata = items
            .iter()
            .any(codex_state::rollout_item_affects_thread_metadata);
        let advances_recency = items
            .iter()
            .any(|item| matches!(item, RolloutItem::EventMsg(EventMsg::TurnStarted(_))));
        let touch = thread_updated_at_touch();
        let update = if affects_metadata {
            self.observe_items_with_update(items, touch, git_origin)
        } else {
            Some(touch)
        };
        let Some(mut update) = update else {
            return;
        };
        if advances_recency {
            update.advance_recency_at =
                Some(codex_state::latest_rollout_recency_at(items).unwrap_or_else(Utc::now));
        }
        self.merge_pending_update(Some(update));
    }

    fn observe_resume_history(&mut self, items: &[RolloutItem]) -> Option<ThreadMetadataPatch> {
        let mut update = self.observe_items_with_update(
            items,
            ThreadMetadataPatch::default(),
            ThreadGitInfoOrigin::HistoricalFill,
        )?;
        // History establishes whether a first message was already seen, but is not
        // a rename operation. Replaying its default title would overwrite a custom
        // SQLite title when the next append commits this repair patch.
        update.title = None;
        Some(update)
    }

    fn observe_items_with_update(
        &mut self,
        items: &[RolloutItem],
        mut update: ThreadMetadataPatch,
        git_origin: ThreadGitInfoOrigin,
    ) -> Option<ThreadMetadataPatch> {
        if items.is_empty() {
            return None;
        }
        for item in items {
            // Resume histories and mixed append batches also contain tool payloads and
            // sampling records. Reuse the live-path classifier before cloning settings;
            // these records cannot change either settings or metadata.
            if !codex_state::rollout_item_affects_thread_metadata(item) {
                continue;
            }
            if let Some(provider) = self.provider_attribution.observe(self.thread_id, item) {
                update.model_provider = Some(provider.to_string());
            }
            if matches!(item, RolloutItem::TurnContext(_)
                | RolloutItem::EventMsg(
                    EventMsg::ThreadSettingsApplied(_) | EventMsg::TurnStarted(_)
                ))
                || matches!(item, RolloutItem::SessionMeta(meta_line) if meta_line.meta.id == self.thread_id)
            {
                let mut previous_settings = self.settings_reducer.settings().clone();
                let explicit = &mut self.explicit_settings;
                let (model, effort, cwd, policy) = match item {
                    RolloutItem::EventMsg(EventMsg::ThreadSettingsApplied(event)) => (
                        true, event.thread_settings.reasoning_effort.is_some(), true, true,
                    ),
                    RolloutItem::TurnContext(turn) if self.settings_reducer.accepts_turn_context(turn) => (
                        true, turn.effort.is_some(),
                        self.settings_reducer.accepts_turn_context_cwd(), true,
                    ),
                    _ => (false, false, false, false),
                };
                // Force just the fields explicitly changed and then actually
                // supplied by a new canonical observation to be emitted again.
                if model && explicit.model.take().is_some() {
                    previous_settings.model = None;
                }
                if effort && explicit.reasoning_effort.take().is_some() {
                    previous_settings.reasoning_effort = None;
                }
                if cwd && explicit.cwd.take().is_some() {
                    previous_settings.cwd = None;
                }
                if policy && explicit.approval_mode.take().is_some() {
                    previous_settings.approval_policy = None;
                }
                if policy && explicit.permission_profile.take().is_some() {
                    previous_settings.permission_profile = None;
                }
                self.settings_reducer.apply_item(item);
                apply_persisted_settings_delta(
                    &previous_settings,
                    self.settings_reducer.settings(),
                    &mut update,
                );
            }
            match item {
                RolloutItem::SessionMeta(meta_line) if meta_line.meta.id == self.thread_id => {
                    update.created_at = parse_session_timestamp(meta_line.meta.timestamp.as_str());
                    update.source = Some(meta_line.meta.source.clone());
                    let historical = git_origin == ThreadGitInfoOrigin::HistoricalFill;
                    observe_optional_header(
                        &mut update.thread_source,
                        &meta_line.meta.thread_source,
                        historical,
                    );
                    observe_optional_header(
                        &mut update.agent_nickname,
                        &meta_line.meta.agent_nickname,
                        historical,
                    );
                    observe_optional_header(
                        &mut update.agent_role,
                        &meta_line.meta.agent_role,
                        historical,
                    );
                    observe_optional_header(
                        &mut update.agent_path,
                        &meta_line.meta.agent_path,
                        historical,
                    );
                    if !meta_line.meta.cli_version.is_empty() {
                        update.cli_version = Some(meta_line.meta.cli_version.clone());
                    }
                    if let Some(git_info) = meta_line.git.clone() {
                        observe_git_info(&mut update, git_info, git_origin);
                    }
                }
                RolloutItem::TurnContext(_) => {}
                RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) => {
                    if let TurnItem::UserMessage(user) = &event.item
                        && !(self.preview_seen && self.first_user_message_seen && self.title_seen)
                    {
                        self.observe_user_message(user, &mut update);
                    }
                }
                RolloutItem::EventMsg(EventMsg::TokenCount(token_count)) => {
                    if let Some(info) = token_count.info.as_ref() {
                        update.token_usage = Some(info.total_token_usage.clone());
                    }
                }
                RolloutItem::EventMsg(EventMsg::ThreadGoalUpdated(event)) => {
                    if !self.preview_seen {
                        let objective = event.goal.objective.trim();
                        if !objective.is_empty() {
                            self.preview_seen = true;
                            update.preview = Some(objective.to_string());
                        }
                    }
                }
                RolloutItem::SessionMeta(_)
                | RolloutItem::ToolManifest(_)
                | RolloutItem::ContextReplay { .. }
                | RolloutItem::SamplingBoundary(_)
                | RolloutItem::ReasoningGeneration(_)
                | RolloutItem::SessionDiagnostics(_)
                | RolloutItem::EventMsg(_)
                | RolloutItem::ResponseItem(_)
                | RolloutItem::InterAgentCommunicationMetadata { .. }
                | RolloutItem::Compacted(_)
                | RolloutItem::WorldState(_)
                | RolloutItem::AdditionalContextState { .. } => {}
            }
        }
        Some(update)
    }

    fn observe_user_message(&mut self, user: &UserMessageItem, update: &mut ThreadMetadataPatch) {
        if !(self.preview_seen && self.first_user_message_seen)
            && let Some(preview) = user_message_preview(user)
        {
            if !self.first_user_message_seen {
                self.first_user_message_seen = true;
                update.first_user_message = Some(preview.clone());
            }
            if !self.preview_seen {
                self.preview_seen = true;
                update.preview = Some(preview);
            }
        }
        if !self.title_seen {
            let message = user.message();
            let title = strip_user_message_prefix(&message);
            if !title.is_empty() {
                self.title_seen = true;
                update.title = Some(title.to_string());
            }
        }
    }

    pub(crate) fn record_explicit_update(&mut self, patch: ThreadMetadataPatch) {
        self.explicit_settings.merge(ThreadMetadataPatch {
            model: patch.model.clone(),
            reasoning_effort: patch.reasoning_effort.clone(),
            cwd: patch.cwd.clone(),
            approval_mode: patch.approval_mode,
            permission_profile: patch.permission_profile.clone(),
            ..Default::default()
        });
        if patch.name.is_some() || patch.title.is_some() {
            self.title_seen = true;
            if let Some(pending) = self.pending_update.as_mut() {
                pending.title = None;
            }
        }
        if let Some(pending) = self.pending_update.as_mut() {
            // These fields have already committed through the explicit owner.
            // Retrying older observations must not restore them or re-submit
            // an acknowledged name/project operation as a durability condition.
            macro_rules! superseded {
                ($($field:ident),* $(,)?) => { $(if patch.$field.is_some() { pending.$field = None; })* };
            }
            superseded!(
                name,
                rollout_path,
                preview,
                title,
                model_provider,
                model,
                reasoning_effort,
                created_at,
                updated_at,
                source,
                thread_source,
                agent_nickname,
                agent_role,
                agent_path,
                cwd,
                cli_version,
                approval_mode,
                permission_profile,
                token_usage,
                first_user_message,
                project_id
            );

            if let (Some(committed), Some(queued)) = (&patch.git_info, &mut pending.git_info) {
                macro_rules! discard_committed_git {
                    ($field:ident) => {
                        if committed.$field.is_some()
                            && patch.git_info_origin.$field == ThreadGitInfoOrigin::Explicit
                        {
                            queued.$field = None;
                            pending.git_info_origin.$field = ThreadGitInfoOrigin::Explicit;
                        }
                    };
                }
                discard_committed_git!(sha);
                discard_committed_git!(branch);
                discard_committed_git!(origin_url);
                if queued.sha.is_none() && queued.branch.is_none() && queued.origin_url.is_none() {
                    pending.git_info = None;
                }
            }
            self.pending_update_generation = self.pending_update_generation.wrapping_add(1);
        }
    }

    fn merge_pending_update(&mut self, update: Option<ThreadMetadataPatch>) {
        let Some(update) = update else {
            return;
        };
        match self.pending_update.as_mut() {
            Some(pending_update) => pending_update.merge(update),
            None => self.pending_update = Some(update),
        }
        self.pending_update_generation = self.pending_update_generation.wrapping_add(1);
    }
}

fn settings_reducer_from_persistence_metadata(
    metadata: &crate::ThreadPersistenceMetadata,
) -> PersistedThreadSettingsReducer {
    let cwd = metadata
        .cwd
        .as_ref()
        .and_then(|cwd| AbsolutePathBuf::from_absolute_path(cwd).ok());
    PersistedThreadSettingsReducer::new(PersistedThreadSettings {
        cwd,
        ..Default::default()
    })
}

fn apply_persisted_settings_delta(
    previous: &PersistedThreadSettings,
    current: &PersistedThreadSettings,
    update: &mut ThreadMetadataPatch,
) {
    if previous.model != current.model
        && let Some(model) = current.model.clone()
    {
        update.model = Some(model);
    }
    if previous.reasoning_effort != current.reasoning_effort
        && let Some(reasoning_effort) = current.reasoning_effort.clone()
    {
        update.reasoning_effort = Some(reasoning_effort);
    }
    if previous.cwd != current.cwd
        && let Some(cwd) = current.cwd.as_ref()
    {
        update.cwd = Some(cwd.to_path_buf());
    }
    if previous.approval_policy != current.approval_policy
        && let Some(approval_policy) = current.approval_policy
    {
        update.approval_mode = Some(approval_policy);
    }
    if previous.permission_profile != current.permission_profile
        && let Some(permission_profile) = current.permission_profile.clone()
    {
        update.permission_profile = Some(permission_profile);
    }
}

fn parse_session_timestamp(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|timestamp| timestamp.with_timezone(&Utc))
        .or_else(|_| {
            NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H-%M-%S")
                .map(|timestamp| DateTime::from_naive_utc_and_offset(timestamp, Utc))
        })
        .ok()
}

fn thread_updated_at_touch() -> ThreadMetadataPatch {
    ThreadMetadataPatch {
        updated_at: Some(Utc::now()),
        ..Default::default()
    }
}

fn update_has_metadata_facts(update: &ThreadMetadataPatch) -> bool {
    update.name.is_some()
        || update.rollout_path.is_some()
        || update.preview.is_some()
        || update.title.is_some()
        || update.model_provider.is_some()
        || update.model.is_some()
        || update.reasoning_effort.is_some()
        || update.created_at.is_some()
        || update.advance_recency_at.is_some()
        || update.source.is_some()
        || update.thread_source.is_some()
        || update.agent_nickname.is_some()
        || update.agent_role.is_some()
        || update.agent_path.is_some()
        || update.cwd.is_some()
        || update.cli_version.is_some()
        || update.approval_mode.is_some()
        || update.permission_profile.is_some()
        || update.token_usage.is_some()
        || update.first_user_message.is_some()
        || update.git_info.is_some()
        || update.project_id.is_some()
}

fn observe_optional_header<T: Clone>(
    field: &mut Option<Option<T>>,
    observation: &Option<T>,
    historical: bool,
) {
    // Retained headers can lack fields added after recording. Missing facts
    // are not explicit clears and must not replace a known observation.
    if !historical || observation.is_some() {
        *field = Some(observation.clone());
    }
}

fn observe_git_info(
    update: &mut ThreadMetadataPatch,
    git_info: GitInfo,
    origin: ThreadGitInfoOrigin,
) {
    let patch = GitInfoPatch {
        sha: git_info.commit_hash.map(|sha| Some(sha.0)),
        branch: git_info.branch.map(Some),
        origin_url: git_info.repository_url.map(Some),
    };
    // No observed facts is distinct from an explicit empty request to drain
    // pending Git compatibility work.
    if patch.sha.is_some() || patch.branch.is_some() || patch.origin_url.is_some() {
        update.merge_git_info(patch, ThreadGitInfoOrigins::all(origin));
    }
}

