use crate::thread_metadata_codec;
use anyhow::Result;
use chrono::DateTime;
use chrono::Utc;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::SandboxPolicy;
use codex_protocol::protocol::SessionSource;
pub use codex_protocol::protocol::SortDirection;
pub use codex_protocol::protocol::ThreadRelationFilter;
pub use codex_protocol::protocol::ThreadSortKey as SortKey;
use codex_protocol::protocol::ThreadSource;
use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use std::collections::HashMap;
use std::path::PathBuf;

/// A pagination anchor used for keyset pagination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anchor {
    /// The timestamp component of the anchor.
    pub ts: DateTime<Utc>,
    /// The thread ID component used to disambiguate equal sort timestamps.
    pub id: Option<ThreadId>,
}

/// A single page of thread metadata results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadsPage {
    /// The thread metadata items in this page.
    pub items: Vec<ThreadMetadata>,
    /// Immediate parents for page items found through the persisted spawn graph.
    pub parent_thread_ids: HashMap<ThreadId, ThreadId>,
    /// The next anchor to use for pagination, if any.
    pub next_anchor: Option<Anchor>,
    /// Rows materialized by the query, including any pagination lookahead.
    /// This does not count SQLite candidate rows visited.
    pub num_scanned_rows: usize,
}

/// The outcome of extracting metadata from a rollout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractionOutcome {
    /// The extracted thread metadata.
    pub metadata: ThreadMetadata,
    /// The explicit parent thread identifier from rollout metadata, if present.
    pub parent_thread_id: Option<ThreadId>,
    /// Whether a valid canonical session metadata record supplied this row.
    pub has_canonical_session_meta: bool,
    /// The number of rollout lines that failed to parse.
    pub parse_errors: usize,
    /// Unreadable external payloads that can be repaired without changing the rollout.
    pub unresolved_payloads: usize,
}

/// Canonical thread metadata derived from rollout files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadMetadata {
    /// Canonical host-owned project assignment.
    pub project_id: Option<String>,
    /// The thread identifier.
    pub id: ThreadId,
    /// Shared session identity, absent until recovered for legacy index rows.
    pub session_id: Option<SessionId>,
    /// Immutable fork provenance from the canonical rollout header.
    pub forked_from_id: Option<ThreadId>,
    /// Original parent in the canonical header, distinct from the current graph edge.
    pub rollout_parent_thread_id: Option<ThreadId>,
    /// Current incoming graph owner, distinct from immutable rollout provenance.
    pub current_parent_thread_id: Option<ThreadId>,
    /// The absolute rollout path on disk.
    pub rollout_path: PathBuf,
    /// The creation timestamp.
    pub created_at: DateTime<Utc>,
    /// The last update timestamp.
    pub updated_at: DateTime<Utc>,
    /// The product recency timestamp.
    pub recency_at: DateTime<Utc>,
    /// The session source (stringified enum).
    pub source: String,
    /// Optional analytics source classification for this thread.
    pub thread_source: Option<ThreadSource>,
    /// Optional random unique nickname assigned to an AgentControl-spawned sub-agent.
    pub agent_nickname: Option<String>,
    /// Optional role (agent_role) assigned to an AgentControl-spawned sub-agent.
    pub agent_role: Option<String>,
    /// Optional canonical agent path assigned to an AgentControl-spawned sub-agent.
    pub agent_path: Option<String>,
    /// Provider attribution from recorded history; empty if unknown.
    pub model_provider: String,
    /// The latest observed model for the thread.
    pub model: Option<String>,
    /// The latest observed reasoning effort for the thread.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// The working directory for the thread.
    pub cwd: PathBuf,
    /// Version of the CLI that created the thread.
    pub cli_version: String,
    /// An explicit thread name or a best-effort title derived from history.
    pub title: String,
    /// Whether `title` is an explicit name, including an explicit empty-name clear.
    /// False preserves legacy fallback to the compatibility name index.
    pub title_is_explicit: bool,
    /// Compatibility-index name, used only when SQLite has no authoritative name.
    pub legacy_name: Option<String>,
    /// Best available user-facing preview for discovery and list display.
    pub preview: Option<String>,
    /// The sandbox policy (stringified enum).
    pub sandbox_policy: String,
    /// The approval mode (stringified enum).
    pub approval_mode: String,
    /// The last observed token usage.
    pub tokens_used: i64,
    /// First user message observed for this thread, if any.
    pub first_user_message: Option<String>,
    /// The archive timestamp, if the thread is archived.
    pub archived_at: Option<DateTime<Utc>>,
    /// The git commit SHA, if known.
    pub git_sha: Option<String>,
    /// The git branch name, if known.
    pub git_branch: Option<String>,
    /// The git origin URL, if known.
    pub git_origin_url: Option<String>,
}

/// Builder data required to construct [`ThreadMetadata`] without parsing filenames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadMetadataBuilder {
    /// The thread identifier.
    pub id: ThreadId,
    /// Canonical shared session identity when available in the rollout header.
    pub session_id: Option<SessionId>,
    /// Immutable fork provenance from the canonical rollout header.
    pub forked_from_id: Option<ThreadId>,
    /// The absolute rollout path on disk.
    pub rollout_path: PathBuf,
    /// The creation timestamp.
    pub created_at: DateTime<Utc>,
    /// The last update timestamp, if known.
    pub updated_at: Option<DateTime<Utc>>,
    /// The product recency timestamp, if known.
    pub recency_at: Option<DateTime<Utc>>,
    /// The session source.
    pub source: SessionSource,
    /// The explicit parent thread identifier, if present.
    pub parent_thread_id: Option<ThreadId>,
    /// Optional analytics source classification for this thread.
    pub thread_source: Option<ThreadSource>,
    /// Optional random unique nickname assigned to the session.
    pub agent_nickname: Option<String>,
    /// Optional role (agent_role) assigned to the session.
    pub agent_role: Option<String>,
    /// Optional canonical agent path assigned to the session.
    pub agent_path: Option<String>,
    /// Provider attribution from recorded history, if known.
    pub model_provider: Option<String>,
    /// The working directory for the thread.
    pub cwd: PathBuf,
    /// Version of the CLI that created the thread.
    pub cli_version: Option<String>,
    /// The sandbox policy.
    pub sandbox_policy: SandboxPolicy,
    /// The approval mode.
    pub approval_mode: AskForApproval,
    /// The archive timestamp, if the thread is archived.
    pub archived_at: Option<DateTime<Utc>>,
    /// The git commit SHA, if known.
    pub git_sha: Option<String>,
    /// The git branch name, if known.
    pub git_branch: Option<String>,
    /// The git origin URL, if known.
    pub git_origin_url: Option<String>,
}

impl ThreadMetadataBuilder {
    /// Create a new builder with required fields and sensible defaults.
    pub fn new(
        id: ThreadId,
        rollout_path: PathBuf,
        created_at: DateTime<Utc>,
        source: SessionSource,
    ) -> Self {
        Self {
            id,
            session_id: None,
            forked_from_id: None,
            rollout_path,
            created_at,
            updated_at: None,
            recency_at: None,
            source,
            parent_thread_id: None,
            thread_source: None,
            agent_nickname: None,
            agent_role: None,
            agent_path: None,
            model_provider: None,
            cwd: PathBuf::new(),
            cli_version: None,
            sandbox_policy: SandboxPolicy::new_read_only_policy(),
            approval_mode: AskForApproval::OnRequest,
            archived_at: None,
            git_sha: None,
            git_branch: None,
            git_origin_url: None,
        }
    }

    /// Build canonical thread metadata, filling missing values from defaults.
    pub fn build(&self) -> ThreadMetadata {
        let source = thread_metadata_codec::encode(&self.source);
        let sandbox_policy = thread_metadata_codec::encode(&self.sandbox_policy);
        let approval_mode = thread_metadata_codec::encode(&self.approval_mode);
        let created_at = canonicalize_datetime(self.created_at);
        let updated_at = self
            .updated_at
            .map(canonicalize_datetime)
            .unwrap_or(created_at);
        let recency_at = self
            .recency_at
            .map(canonicalize_datetime)
            .unwrap_or(updated_at);
        ThreadMetadata {
            project_id: None,
            id: self.id,
            session_id: self.session_id,
            forked_from_id: self.forked_from_id,
            rollout_parent_thread_id: self.parent_thread_id,
            current_parent_thread_id: None,
            rollout_path: self.rollout_path.clone(),
            created_at,
            updated_at,
            recency_at,
            source,
            thread_source: self.thread_source.clone(),
            agent_nickname: self.agent_nickname.clone(),
            agent_role: self.agent_role.clone(),
            agent_path: self
                .agent_path
                .clone()
                .or_else(|| self.source.get_agent_path().map(Into::into)),
            model_provider: self.model_provider.clone().unwrap_or_default(),
            model: None,
            reasoning_effort: None,
            cwd: self.cwd.clone(),
            cli_version: self.cli_version.clone().unwrap_or_default(),
            title: String::new(),
            title_is_explicit: false,
            legacy_name: None,
            preview: None,
            sandbox_policy,
            approval_mode,
            tokens_used: 0,
            first_user_message: None,
            archived_at: self
                .archived_at
                .map(|dt| epoch_seconds_to_datetime(datetime_to_epoch_seconds(dt)).unwrap_or(dt)),
            git_sha: self.git_sha.clone(),
            git_branch: self.git_branch.clone(),
            git_origin_url: self.git_origin_url.clone(),
        }
    }
}

impl ThreadMetadata {
    /// The keyset position of this row, including the tie-breaker for equal timestamps.
    pub fn sort_anchor(&self, sort_key: SortKey) -> Anchor {
        let ts = match sort_key {
            SortKey::CreatedAt => self.created_at,
            SortKey::UpdatedAt => self.updated_at,
            SortKey::RecencyAt => self.recency_at,
        };
        Anchor {
            ts,
            id: Some(self.id),
        }
    }

    /// Resolve a canonical name without confusing a derived first-message title with one.
    pub fn thread_name(&self) -> Option<&str> {
        let title = self.title.trim();
        if self.title_is_explicit {
            return (!title.is_empty()).then_some(title);
        }
        if !title.is_empty() && self.first_user_message.as_deref().map(str::trim) != Some(title) {
            return Some(title);
        }
        self.legacy_name.as_deref()
    }

    /// Preserve existing non-null Git fields when rollout-derived metadata is reconciled.
    pub fn prefer_existing_git_info(&mut self, existing: &Self) {
        if existing.git_sha.is_some() {
            self.git_sha = existing.git_sha.clone();
        }
        if existing.git_branch.is_some() {
            self.git_branch = existing.git_branch.clone();
        }
        if existing.git_origin_url.is_some() {
            self.git_origin_url = existing.git_origin_url.clone();
        }
    }

    /// Preserve explicit names and clears; retain the best-effort legacy title heuristic
    /// only for rows whose explicit-name authority predates the persisted marker.
    pub fn prefer_existing_explicit_title(&mut self, existing: &Self) {
        if existing.title_is_explicit {
            self.title = existing.title.clone();
            self.title_is_explicit = true;
            return;
        }
        let existing_title = existing.title.trim();
        if existing_title.is_empty()
            || existing.first_user_message.as_deref().map(str::trim) == Some(existing_title)
        {
            return;
        }

        let title = self.title.trim();
        if title.is_empty() || self.first_user_message.as_deref().map(str::trim) == Some(title) {
            self.title = existing.title.clone();
        }
    }
}

fn canonicalize_datetime(dt: DateTime<Utc>) -> DateTime<Utc> {
    epoch_millis_to_datetime(datetime_to_epoch_millis(dt)).unwrap_or(dt)
}

#[derive(Debug)]
pub(crate) struct ThreadRow {
    project_id: Option<String>,
    id: String,
    session_id: Option<String>,
    forked_from_id: Option<String>,
    rollout_parent_thread_id: Option<String>,
    current_parent_thread_id: Option<String>,
    rollout_path: String,
    created_at: i64,
    updated_at: i64,
    recency_at: i64,
    source: String,
    thread_source: Option<String>,
    agent_nickname: Option<String>,
    agent_role: Option<String>,
    agent_path: Option<String>,
    model_provider: String,
    model: Option<String>,
    reasoning_effort: Option<String>,
    cwd: String,
    cli_version: String,
    title: String,
    title_is_explicit: bool,
    legacy_name: Option<String>,
    preview: String,
    sandbox_policy: String,
    approval_mode: String,
    tokens_used: i64,
    first_user_message: String,
    archived_at: Option<i64>,
    git_sha: Option<String>,
    git_branch: Option<String>,
    git_origin_url: Option<String>,
}

impl ThreadRow {
    pub(crate) fn try_from_row(row: &SqliteRow) -> Result<Self> {
        Ok(Self {
            id: row.try_get("id")?,
            session_id: row.try_get("session_id")?,
            forked_from_id: row.try_get("forked_from_id")?,
            rollout_parent_thread_id: row.try_get("rollout_parent_thread_id")?,
            current_parent_thread_id: row.try_get("current_parent_thread_id")?,
            rollout_path: row.try_get("rollout_path")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
            recency_at: row.try_get("recency_at")?,
            source: row.try_get("source")?,
            thread_source: row.try_get("thread_source")?,
            agent_nickname: row.try_get("agent_nickname")?,
            agent_role: row.try_get("agent_role")?,
            agent_path: row.try_get("agent_path")?,
            model_provider: row.try_get("model_provider")?,
            model: row.try_get("model")?,
            reasoning_effort: row.try_get("reasoning_effort")?,
            cwd: row.try_get("cwd")?,
            cli_version: row.try_get("cli_version")?,
            title: row.try_get("title")?,
            title_is_explicit: row.try_get("title_is_explicit")?,
            legacy_name: row.try_get("legacy_name")?,
            preview: row.try_get("preview")?,
            sandbox_policy: row.try_get("sandbox_policy")?,
            approval_mode: row.try_get("approval_mode")?,
            tokens_used: row.try_get("tokens_used")?,
            first_user_message: row.try_get("first_user_message")?,
            archived_at: row.try_get("archived_at")?,
            project_id: row.try_get("project_id")?,
            git_sha: row.try_get("git_sha")?,
            git_branch: row.try_get("git_branch")?,
            git_origin_url: row.try_get("git_origin_url")?,
        })
    }
}

impl TryFrom<ThreadRow> for ThreadMetadata {
    type Error = anyhow::Error;

    fn try_from(row: ThreadRow) -> std::result::Result<Self, Self::Error> {
        let ThreadRow {
            id,
            session_id,
            forked_from_id,
            rollout_parent_thread_id,
            current_parent_thread_id,
            rollout_path,
            created_at,
            updated_at,
            recency_at,
            source,
            thread_source,
            agent_nickname,
            agent_role,
            agent_path,
            model_provider,
            model,
            reasoning_effort,
            cwd,
            cli_version,
            title,
            title_is_explicit,
            legacy_name,
            preview,
            sandbox_policy,
            approval_mode,
            tokens_used,
            first_user_message,
            archived_at,
            project_id,
            git_sha,
            git_branch,
            git_origin_url,
        } = row;
        let thread_source = thread_source
            .map(|thread_source| thread_source.parse())
            .transpose()
            .map_err(anyhow::Error::msg)?;
        Ok(Self {
            id: ThreadId::try_from(id)?,
            session_id: session_id.map(SessionId::try_from).transpose()?,
            forked_from_id: forked_from_id.map(ThreadId::try_from).transpose()?,
            rollout_parent_thread_id: rollout_parent_thread_id.map(ThreadId::try_from).transpose()?,
            current_parent_thread_id: current_parent_thread_id
                .map(ThreadId::try_from)
                .transpose()?,
            rollout_path: PathBuf::from(rollout_path),
            created_at: epoch_millis_to_datetime(created_at)?,
            updated_at: epoch_millis_to_datetime(updated_at)?,
            recency_at: epoch_millis_to_datetime(recency_at)?,
            source,
            thread_source,
            agent_nickname,
            agent_role,
            agent_path,
            model_provider,
            model,
            reasoning_effort: reasoning_effort
                .and_then(|value| value.parse::<ReasoningEffort>().ok()),
            cwd: PathBuf::from(cwd),
            cli_version,
            title,
            title_is_explicit,
            legacy_name,
            preview: (!preview.is_empty()).then_some(preview),
            sandbox_policy,
            approval_mode,
            tokens_used,
            first_user_message: (!first_user_message.is_empty()).then_some(first_user_message),
            archived_at: archived_at.map(epoch_seconds_to_datetime).transpose()?,
            project_id,
            git_sha,
            git_branch,
            git_origin_url,
        })
    }
}

pub(crate) fn datetime_to_epoch_millis(dt: DateTime<Utc>) -> i64 {
    dt.timestamp_millis()
}

pub(crate) fn datetime_to_epoch_seconds(dt: DateTime<Utc>) -> i64 {
    dt.timestamp()
}

pub(crate) fn epoch_millis_to_datetime(value: i64) -> Result<DateTime<Utc>> {
    DateTime::<Utc>::from_timestamp_millis(value)
        .ok_or_else(|| anyhow::anyhow!("invalid unix timestamp millis: {value}"))
}

pub(crate) fn epoch_seconds_to_datetime(value: i64) -> Result<DateTime<Utc>> {
    DateTime::<Utc>::from_timestamp(value, 0)
        .ok_or_else(|| anyhow::anyhow!("invalid unix timestamp seconds: {value}"))
}

impl ThreadMetadata {
    /// Decode canonical and legacy source spellings consistently for listing and direct resume.
    pub fn session_source(&self) -> codex_protocol::protocol::SessionSource {
        crate::thread_metadata_codec::decode(&self.source)
            .unwrap_or(codex_protocol::protocol::SessionSource::Unknown)
    }
}
