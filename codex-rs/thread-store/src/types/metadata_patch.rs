use std::path::PathBuf;

use chrono::DateTime;
use chrono::Utc;
use codex_protocol::ThreadId;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::TokenUsage;
use serde::Deserialize;
use serde::Serialize;

use super::ClearableField;
use super::optional_option;

/// Patch for thread Git metadata.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitInfoPatch {
    /// Replacement commit SHA, clear request, or no-op.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_option"
    )]
    pub sha: ClearableField<String>,
    /// Replacement branch name, clear request, or no-op.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_option"
    )]
    pub branch: ClearableField<String>,
    /// Replacement origin URL, clear request, or no-op.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_option"
    )]
    pub origin_url: ClearableField<String>,
}

impl GitInfoPatch {
    /// Merges another patch into this one using field-presence semantics.
    ///
    /// Omitted fields in `next` leave the current patch unchanged. Present fields replace the
    /// current value, including clear requests like `Some(None)`.
    pub fn merge(&mut self, next: Self) {
        if next.sha.is_some() {
            self.sha = next.sha;
        }
        if next.branch.is_some() {
            self.branch = next.branch;
        }
        if next.origin_url.is_some() {
            self.origin_url = next.origin_url;
        }
    }
}

/// Source of a present field in a thread Git metadata patch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadGitInfoOrigin {
    /// Explicit caller request, including intentional field clears.
    #[default]
    Explicit,
    /// Git facts captured at creation or in a newly accepted live append.
    LiveObservation,
    /// Historical Git facts that can fill missing metadata, not replace a known value.
    HistoricalFill,
}

/// Origins are tracked separately because a coalesced patch can mix live and historical facts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThreadGitInfoOrigins {
    /// Source of the commit SHA patch, if present.
    pub sha: ThreadGitInfoOrigin,
    /// Source of the branch patch, if present.
    pub branch: ThreadGitInfoOrigin,
    /// Source of the origin URL patch, if present.
    pub origin_url: ThreadGitInfoOrigin,
}

impl ThreadGitInfoOrigins {
    /// Use the same source for each present Git field.
    pub const fn all(origin: ThreadGitInfoOrigin) -> Self {
        Self {
            sha: origin,
            branch: origin,
            origin_url: origin,
        }
    }

    fn is_explicit(value: &impl PartialEq<Self>) -> bool {
        *value == Self::default()
    }
}

/// Patch for thread metadata.
///
/// `None` leaves a field unchanged; fields whose value may itself be cleared
/// use an inner `Option`, where `Some(None)` clears the field. Git fields
/// additionally carry their update authority in [`Self::git_info_origin`].
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ThreadMetadataPatch {
    /// Replacement user-facing thread name.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_option"
    )]
    pub name: ClearableField<String>,
    /// Known local rollout path for stores that expose one.
    pub rollout_path: Option<PathBuf>,
    /// Best available preview text for discovery/listing.
    pub preview: Option<String>,
    /// Best-effort title derived from history.
    pub title: Option<String>,
    /// Recorded provider provenance, not a provider setting.
    pub model_provider: Option<String>,
    /// Latest observed model.
    pub model: Option<String>,
    /// Latest observed reasoning effort.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_option"
    )]
    pub reasoning_effort: ClearableField<ReasoningEffort>,
    /// Creation timestamp when known.
    pub created_at: Option<DateTime<Utc>>,
    /// Last update timestamp for this metadata observation.
    pub updated_at: Option<DateTime<Utc>>,
    /// Advance product recency to at least this timestamp.
    pub advance_recency_at: Option<DateTime<Utc>>,
    /// Session source.
    pub source: Option<SessionSource>,
    /// Optional analytics source classification.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_option"
    )]
    pub thread_source: ClearableField<ThreadSource>,
    /// Optional agent nickname.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_option"
    )]
    pub agent_nickname: ClearableField<String>,
    /// Optional agent role.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_option"
    )]
    pub agent_role: ClearableField<String>,
    /// Optional canonical agent path.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_option"
    )]
    pub agent_path: ClearableField<String>,
    /// Working directory.
    pub cwd: Option<PathBuf>,
    /// CLI version that created the thread.
    pub cli_version: Option<String>,
    /// Approval mode.
    pub approval_mode: Option<AskForApproval>,
    /// Canonical runtime permissions.
    pub permission_profile: Option<PermissionProfile>,
    /// Last observed token usage.
    pub token_usage: Option<TokenUsage>,
    /// First user message observed for this thread.
    pub first_user_message: Option<String>,
    /// Git metadata patch.
    pub git_info: Option<GitInfoPatch>,
    /// Origins of the present Git fields. Older callers default to explicit requests.
    #[serde(default, skip_serializing_if = "ThreadGitInfoOrigins::is_explicit")]
    pub git_info_origin: ThreadGitInfoOrigins,
    /// Initial project assignment supplied with thread creation.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_option"
    )]
    pub project_id: ClearableField<String>,
}

impl ThreadMetadataPatch {
    /// Merges another patch into this one using field-presence semantics.
    ///
    /// Omitted fields in `next` leave the current patch unchanged. Present fields replace the
    /// current value, including clear requests like `Some(None)`. Git fields carry the origin
    /// of the retained value, and a historical fill cannot displace a live or explicit fact.
    /// Recency advances compose by maximum so coalescing cannot lose an advance.
    pub fn merge(&mut self, next: Self) {
        if next.name.is_some() {
            self.name = next.name;
        }
        if next.rollout_path.is_some() {
            self.rollout_path = next.rollout_path;
        }
        if next.preview.is_some() {
            self.preview = next.preview;
        }
        if next.title.is_some() {
            self.title = next.title;
        }
        if next.model_provider.is_some() {
            self.model_provider = next.model_provider;
        }
        if next.model.is_some() {
            self.model = next.model;
        }
        if next.reasoning_effort.is_some() {
            self.reasoning_effort = next.reasoning_effort;
        }
        if next.created_at.is_some() {
            self.created_at = next.created_at;
        }
        if next.updated_at.is_some() {
            self.updated_at = next.updated_at;
        }
        if let Some(next_recency) = next.advance_recency_at {
            self.advance_recency_at = Some(
                self.advance_recency_at
                    .map_or(next_recency, |current| current.max(next_recency)),
            );
        }
        if next.source.is_some() {
            self.source = next.source;
        }
        if next.thread_source.is_some() {
            self.thread_source = next.thread_source;
        }
        if next.agent_nickname.is_some() {
            self.agent_nickname = next.agent_nickname;
        }
        if next.agent_role.is_some() {
            self.agent_role = next.agent_role;
        }
        if next.agent_path.is_some() {
            self.agent_path = next.agent_path;
        }
        if next.cwd.is_some() {
            self.cwd = next.cwd;
        }
        if next.cli_version.is_some() {
            self.cli_version = next.cli_version;
        }
        if next.approval_mode.is_some() {
            self.approval_mode = next.approval_mode;
        }
        if next.permission_profile.is_some() {
            self.permission_profile = next.permission_profile;
        }
        if next.token_usage.is_some() {
            self.token_usage = next.token_usage;
        }
        if next.first_user_message.is_some() {
            self.first_user_message = next.first_user_message;
        }
        if let Some(git_info) = next.git_info {
            self.merge_git_info(git_info, next.git_info_origin);
        }
        if next.project_id.is_some() {
            self.project_id = next.project_id;
        }
    }

    pub(crate) fn merge_git_info(&mut self, next: GitInfoPatch, origins: ThreadGitInfoOrigins) {
        fn merge_field(
            current: &mut ClearableField<String>,
            current_origin: &mut ThreadGitInfoOrigin,
            next: ClearableField<String>,
            next_origin: ThreadGitInfoOrigin,
        ) {
            if next.is_some()
                && (next_origin != ThreadGitInfoOrigin::HistoricalFill
                    || current.is_none()
                    || *current_origin == ThreadGitInfoOrigin::HistoricalFill)
            {
                *current = next;
                *current_origin = next_origin;
            }
        }

        let current = self.git_info.get_or_insert_with(GitInfoPatch::default);
        merge_field(
            &mut current.sha,
            &mut self.git_info_origin.sha,
            next.sha,
            origins.sha,
        );
        merge_field(
            &mut current.branch,
            &mut self.git_info_origin.branch,
            next.branch,
            origins.branch,
        );
        merge_field(
            &mut current.origin_url,
            &mut self.git_info_origin.origin_url,
            next.origin_url,
            origins.origin_url,
        );
    }

    /// A touch alone may be coalesced. Explicit clears and recency advances are
    /// facts, while Git origins only qualify their corresponding fields.
    pub(crate) fn has_metadata_facts(&self) -> bool {
        !matches!(
            self,
            Self {
                name: None,
                rollout_path: None,
                preview: None,
                title: None,
                model_provider: None,
                model: None,
                reasoning_effort: None,
                created_at: None,
                updated_at: _,
                advance_recency_at: None,
                source: None,
                thread_source: None,
                agent_nickname: None,
                agent_role: None,
                agent_path: None,
                cwd: None,
                cli_version: None,
                approval_mode: None,
                permission_profile: None,
                token_usage: None,
                first_user_message: None,
                git_info: None,
                git_info_origin: _,
                project_id: None,
            }
        )
    }

    pub fn is_empty(&self) -> bool {
        self.updated_at.is_none() && !self.has_metadata_facts()
    }
}

/// Parameters for patching mutable thread metadata.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpdateThreadMetadataParams {
    /// Thread id to update.
    pub thread_id: ThreadId,
    /// Patch to apply.
    pub patch: ThreadMetadataPatch,
    /// Whether archived threads are eligible.
    pub include_archived: bool,
}
