use codex_utils_absolute_path as path_utils;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::ops::ControlFlow;
use std::path::Path;
use std::path::PathBuf;
use time::OffsetDateTime;
use time::PrimitiveDateTime;
use time::format_description::FormatItem;
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
use uuid::Uuid;

use super::ARCHIVED_SESSIONS_SUBDIR;
use super::SESSIONS_SUBDIR;
use super::compression;
use crate::RolloutRecorder;
use crate::metadata::RolloutMetadataAccumulator;
use crate::protocol::EventMsg;
use crate::state_integration;
use codex_protocol::ThreadId;
use codex_protocol::items::TurnItem;
use codex_protocol::persisted_thread_settings::PersistedThreadSettingsReducer;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::RolloutLine;
use codex_protocol::protocol::SessionMetaLine;
use codex_protocol::protocol::SessionSource;
pub use codex_protocol::protocol::SortDirection;
use codex_protocol::protocol::ThreadHistoryMode;
pub use codex_protocol::protocol::ThreadSortKey;
use codex_protocol::protocol::user_message_preview;

/// Returned page of thread (thread) summaries.
#[derive(Debug, Default, PartialEq)]
pub struct ThreadsPage {
    /// Thread summaries ordered newest first.
    pub items: Vec<ThreadItem>,
    /// Opaque pagination token. Follow it even if the page is short or empty.
    pub next_cursor: Option<Cursor>,
    /// Total number of files touched while scanning this request.
    pub num_scanned_files: usize,
    /// Whether title filtering ended at its candidate-window limit.
    pub reached_scan_cap: bool,
}

/// Summary information for a thread rollout file.
#[derive(Debug, PartialEq, Default)]
pub struct ThreadItem {
    /// Absolute path to the rollout file.
    pub path: PathBuf,
    /// Thread ID from session metadata.
    pub thread_id: Option<ThreadId>,
    /// First user message captured for this thread, if any.
    pub first_user_message: Option<String>,
    /// Persisted user-facing thread title, when supplied by the state DB.
    pub title: Option<String>,
    /// Best available user-facing preview for discovery and list display.
    pub preview: Option<String>,
    /// Working directory from session metadata.
    pub cwd: Option<PathBuf>,
    /// Git branch from session metadata.
    pub git_branch: Option<String>,
    /// Git commit SHA from session metadata.
    pub git_sha: Option<String>,
    /// Git origin URL from session metadata.
    pub git_origin_url: Option<String>,
    /// Session source from session metadata.
    pub source: Option<SessionSource>,
    /// Persisted thread history contract selected when this thread was created.
    pub history_mode: ThreadHistoryMode,
    /// Immediate control/spawn parent thread id from session metadata.
    pub parent_thread_id: Option<ThreadId>,
    /// Random unique nickname from session metadata for AgentControl-spawned sub-agents.
    pub agent_nickname: Option<String>,
    /// Role (agent_role) from session metadata for AgentControl-spawned sub-agents.
    pub agent_role: Option<String>,
    /// Model provider from session metadata.
    pub model_provider: Option<String>,
    /// CLI version from session metadata.
    pub cli_version: Option<String>,
    /// RFC3339 creation instant from canonical SessionMeta when available.
    /// A damaged legacy header may fall back to the filename's second precision.
    pub created_at: Option<String>,
    /// RFC3339 timestamp string for the most recent update (from file mtime).
    pub updated_at: Option<String>,
    /// RFC3339 timestamp string used for product recency ordering.
    pub recency_at: Option<String>,
}

#[derive(Clone, Default)]
pub(crate) struct HeadTailSummary {
    saw_session_meta: bool,
    thread_id: Option<ThreadId>,
    first_user_message: Option<String>,
    preview: Option<String>,
    cwd: Option<PathBuf>,
    git_branch: Option<String>,
    git_sha: Option<String>,
    git_origin_url: Option<String>,
    source: Option<SessionSource>,
    history_mode: ThreadHistoryMode,
    parent_thread_id: Option<ThreadId>,
    agent_nickname: Option<String>,
    agent_role: Option<String>,
    model_provider: Option<String>,
    cli_version: Option<String>,
    created_at: Option<String>,
    recency_at: Option<String>,
}

// Filesystem fallback listing must consider every candidate: truncating before
// sorting or filtering can hide threads permanently, even across cursor pages.
// Created-time traversal stops once the page is full; other sorts enumerate
// candidates to establish their order. Indexed preview reads remain bounded;
// filesystem recovery streams history on a source-version cache miss.
const HEAD_RECORD_LIMIT: usize = 10;
const USER_EVENT_SCAN_LIMIT: usize = 200;
// Hydrated summaries a full-summary listing may hold before it keeps only the
// `page_size + 1` best ones. Every candidate is still hydrated and considered.
const RECENCY_COMPACTION_FLOOR: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadListLayout {
    NestedByDate,
    Flat,
}

pub struct ThreadListConfig<'a> {
    pub allowed_sources: &'a [SessionSource],
    pub model_providers: Option<&'a [String]>,
    pub cwd_filters: Option<&'a [PathBuf]>,
    pub default_provider: &'a str,
    /// Archived listings retain materialized sessions even before a preview exists.
    pub include_empty_preview: bool,
    pub layout: ThreadListLayout,
}

/// Pagination cursor identifying the last item in a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    ts: OffsetDateTime,
    id: Option<ThreadId>,
    canonical_created_at: bool,
}

impl Cursor {
    pub(crate) fn with_thread_id(ts: OffsetDateTime, id: ThreadId) -> Self {
        Self { ts, id: Some(id), canonical_created_at: false }
    }

    /// Prefix on filesystem CreatedAt cursors using the canonical UTC key.
    /// Unversioned cursors resume their original filename ordering.
    pub const CANONICAL_CREATED_AT_PREFIX: &str = "created-at-v2|";

    pub fn uses_canonical_created_at(&self) -> bool {
        self.canonical_created_at
    }

    pub fn timestamp(&self) -> OffsetDateTime {
        self.ts
    }

    pub(crate) fn thread_id(&self) -> Option<ThreadId> {
        self.id
    }
}

#[derive(Clone, Copy)]
struct ListingAnchor {
    ts: OffsetDateTime,
    id: Option<Uuid>,
}

impl ListingAnchor {
    fn from_cursor(cursor: &Cursor) -> Self {
        Self {
            ts: cursor.ts,
            id: cursor
                .id
                .and_then(|id| Uuid::parse_str(&id.to_string()).ok()),
        }
    }

    fn should_skip(self, ts: OffsetDateTime, id: Uuid, ascending: bool) -> bool {
        let ordering = match self.id {
            Some(anchor_id) => (ts, id).cmp(&(self.ts, anchor_id)),
            None => ts.cmp(&self.ts),
        };
        if ascending {
            !ordering.is_gt()
        } else {
            !ordering.is_lt()
        }
    }
}

/// Visitor interface to customize behavior when visiting each rollout file
/// in `walk_rollout_files`.
///
/// We need to apply different logic if we're ultimately going to be returning
/// threads ordered by created_at or updated_at.
trait RolloutFileVisitor {
    fn includes(&self, _path: &Path) -> bool {
        true
    }

    fn visit(
        &mut self,
        ts: OffsetDateTime,
        id: Uuid,
        path: PathBuf,
    ) -> impl std::future::Future<Output = ControlFlow<()>> + Send;
}

pub(crate) type RolloutPathFilter<'a> = Option<&'a (dyn Fn(&Path) -> bool + Sync)>;

struct FilteredRolloutVisitor<'a, V> {
    visitor: &'a mut V,
    path_filter: RolloutPathFilter<'a>,
}

impl<V: RolloutFileVisitor> RolloutFileVisitor for FilteredRolloutVisitor<'_, V> {
    fn includes(&self, path: &Path) -> bool {
        self.path_filter.is_none_or(|filter| filter(path))
    }

    fn visit(
        &mut self,
        ts: OffsetDateTime,
        id: Uuid,
        path: PathBuf,
    ) -> impl std::future::Future<Output = ControlFlow<()>> + Send {
        self.visitor.visit(ts, id, path)
    }
}

/// Collects thread items during directory traversal in created_at order,
/// applying pagination and filters inline.
struct FilesByCreatedAtVisitor<'a, 'search, S> {
    items: &'a mut Vec<ThreadItem>,
    page_size: usize,
    more_matches_available: bool,
    search: Option<SearchPage<'search, S>>,
    search_error: Option<io::Error>,
    allowed_sources: &'a [SessionSource],
    provider_matcher: Option<&'a ProviderMatcher<'a>>,
    cwd_filters: Option<&'a [PathBuf]>,
    default_provider: &'a str,
    include_empty_preview: bool,
}

impl<S: ListingSearch> RolloutFileVisitor for FilesByCreatedAtVisitor<'_, '_, S> {
    async fn visit(&mut self, _ts: OffsetDateTime, _id: Uuid, path: PathBuf) -> ControlFlow<()> {
        if self.page_size == 0 {
            return ControlFlow::Break(());
        }
        let updated_at = file_modified_time(&path)
            .await
            .unwrap_or(None)
            .and_then(format_rfc3339);
        if let Some(item) = build_thread_item(
            path,
            self.allowed_sources,
            self.provider_matcher,
            self.cwd_filters,
            updated_at,
            self.default_provider,
            self.include_empty_preview,
        )
        .await
        {
            if let Some(search) = self.search.as_mut() {
                return match search.push(item).await {
                    Ok(false) => ControlFlow::Continue(()),
                    Ok(true) => {
                        self.more_matches_available = true;
                        ControlFlow::Break(())
                    }
                    Err(error) => {
                        self.search_error = Some(error);
                        ControlFlow::Break(())
                    }
                };
            }
            if self.items.len() == self.page_size {
                self.more_matches_available = true;
                return ControlFlow::Break(());
            }
            self.items.push(item);
        }
        ControlFlow::Continue(())
    }
}

/// Collect lightweight candidates for sorts that need ordering before summary reads.
struct FilesByUpdatedAtVisitor {
    candidates: Vec<ThreadCandidate>,
    desc_anchor: Option<ListingAnchor>,
}

impl RolloutFileVisitor for FilesByUpdatedAtVisitor {
    async fn visit(&mut self, _ts: OffsetDateTime, id: Uuid, path: PathBuf) -> ControlFlow<()> {
        let updated_at = file_modified_time(&path).await.unwrap_or(None);
        // When an mtime cannot be used as the public cursor, only the
        // hydrated summary can determine its effective key. Keep that row.
        if !updated_at.is_some_and(|ts| {
            (0..=9999).contains(&ts.year())
                && self.desc_anchor.is_some_and(|anchor| anchor.should_skip(ts, id, false))
        }) {
            self.candidates.push(ThreadCandidate {
                path,
                id,
                updated_at,
                ordinal: self.candidates.len(),
            });
        }
        ControlFlow::Continue(())
    }
}

impl serde::Serialize for Cursor {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let ts_str = self
            .ts
            .format(&Rfc3339)
            .map_err(|e| serde::ser::Error::custom(format!("format error: {e}")))?;
        let prefix = if self.canonical_created_at { Self::CANONICAL_CREATED_AT_PREFIX } else { "" };
        match self.id {
            Some(id) => serializer.serialize_str(&format!("{prefix}{ts_str}|{id}")),
            None => serializer.serialize_str(&format!("{prefix}{ts_str}")),
        }
    }
}

impl<'de> serde::Deserialize<'de> for Cursor {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        parse_cursor(&s).ok_or_else(|| serde::de::Error::custom("invalid cursor"))
    }
}

impl TryFrom<codex_state::Anchor> for Cursor {
    type Error = io::Error;

    fn try_from(anchor: codex_state::Anchor) -> io::Result<Self> {
        let nanos = i128::from(anchor.ts.timestamp()) * 1_000_000_000
            + i128::from(anchor.ts.timestamp_subsec_nanos());
        let ts = OffsetDateTime::from_unix_timestamp_nanos(nanos)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if !(0..=9999).contains(&ts.year()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "thread listing cursor timestamp is outside the RFC 3339 year range",
            ));
        }
        Ok(Self { ts, id: anchor.id, canonical_created_at: false })
    }
}

/// Retrieve recorded thread file paths with token pagination. The returned `next_cursor`
/// can be supplied on the next call to resume after the last returned item, resilient to
/// concurrent new sessions being appended. Ordering is stable by the requested sort key
/// (timestamp desc).
#[expect(
    clippy::too_many_arguments,
    reason = "Preserve the existing pagination and filter API used by rollout callers"
)]
pub async fn get_threads(
    codex_home: &Path,
    page_size: usize,
    cursor: Option<&Cursor>,
    sort_key: ThreadSortKey,
    allowed_sources: &[SessionSource],
    model_providers: Option<&[String]>,
    cwd_filters: Option<&[PathBuf]>,
    default_provider: &str,
) -> io::Result<ThreadsPage> {
    let root = codex_home.join(SESSIONS_SUBDIR);
    get_threads_in_root(
        root,
        page_size,
        cursor,
        sort_key,
        ThreadListConfig {
            allowed_sources,
            model_providers,
            cwd_filters,
            default_provider,
            include_empty_preview: false,
            layout: ThreadListLayout::NestedByDate,
        },
    )
    .await
}

/// Retrieve a filesystem-backed page in ascending order with one bounded
/// traversal. Unlike reversing paginated descending results, this does not
/// revisit the same rollout files for every intermediate page.
#[expect(
    clippy::too_many_arguments,
    reason = "Preserve the existing pagination and filter API used by rollout callers"
)]
pub async fn get_threads_ascending(
    codex_home: &Path,
    page_size: usize,
    cursor: Option<&Cursor>,
    sort_key: ThreadSortKey,
    allowed_sources: &[SessionSource],
    model_providers: Option<&[String]>,
    cwd_filters: Option<&[PathBuf]>,
    default_provider: &str,
) -> io::Result<ThreadsPage> {
    get_threads_in_root_ascending(
        codex_home.join(SESSIONS_SUBDIR),
        page_size,
        cursor,
        sort_key,
        ThreadListConfig {
            allowed_sources,
            model_providers,
            cwd_filters,
            default_provider,
            include_empty_preview: false,
            layout: ThreadListLayout::NestedByDate,
        },
    )
    .await
}

pub async fn get_threads_in_root(
    root: PathBuf,
    page_size: usize,
    cursor: Option<&Cursor>,
    sort_key: ThreadSortKey,
    config: ThreadListConfig<'_>,
) -> io::Result<ThreadsPage> {
    get_threads_in_root_by_summary(root, page_size, cursor, sort_key, config, false, None).await
}

pub async fn get_threads_in_root_ascending(
    root: PathBuf,
    page_size: usize,
    cursor: Option<&Cursor>,
    sort_key: ThreadSortKey,
    config: ThreadListConfig<'_>,
) -> io::Result<ThreadsPage> {
    get_threads_in_root_by_summary(root, page_size, cursor, sort_key, config, true, None).await
}

/// Async filtering over small, ordered batches of filesystem summaries.
pub(crate) trait ListingSearch: Sync {
    fn retain(&self, items: &mut Vec<ThreadItem>) -> impl std::future::Future<Output = io::Result<()>> + Send;
}

struct NoListingSearch;
impl ListingSearch for NoListingSearch {
    async fn retain(&self, _: &mut Vec<ThreadItem>) -> io::Result<()> {
        Ok(())
    }
}

/// One ordered traversal can examine a larger candidate window for sparse
/// searches without projecting the whole window again for each dense page.
struct SearchPage<'a, S> {
    search: &'a S,
    items: Vec<ThreadItem>,
    batch: Vec<ThreadItem>,
    remaining: usize,
    page_size: usize,
    sort_key: ThreadSortKey,
    canonical_created_at: bool,
    last_candidate: Option<Cursor>,
    batch_target: usize,
}

impl<'a, S: ListingSearch> SearchPage<'a, S> {
    fn new(search: &'a S, page_size: usize, sort_key: ThreadSortKey, canonical_created_at: bool) -> Self {
        Self {
            search,
            items: Vec::new(),
            batch: Vec::new(),
            remaining: page_size.saturating_mul(8).clamp(256, 2048),
            page_size,
            sort_key,
            canonical_created_at,
            last_candidate: None,
            batch_target: page_size.saturating_add(1).max(1),
        }
    }

    // The first candidate after the budget is only a continuation sentinel.
    async fn push(&mut self, item: ThreadItem) -> io::Result<bool> {
        if self.remaining == 0 {
            return Ok(true);
        }
        self.remaining -= 1;
        self.last_candidate = build_next_cursor(std::slice::from_ref(&item), self.sort_key, self.canonical_created_at);
        self.batch.push(item);
        if self.batch.len() >= self.batch_target {
            let examined = self.batch.len();
            let before = self.items.len();
            self.flush().await?;
            let found = self.items.len() - before;
            let needed = self.page_size.saturating_add(1).saturating_sub(self.items.len());
            // Preserve dense early-stop when rejected candidates are rare.
            // After sparse batches, grow the work per title-index lookup;
            // the total candidate budget remains unchanged.
            self.batch_target = if found >= examined.div_ceil(2) {
                needed.max(1)
            } else if self.batch_target < 16 {
                16
            } else {
                self.batch_target.saturating_mul(2)
            };
        }
        Ok(self.items.len() > self.page_size)
    }

    async fn flush(&mut self) -> io::Result<()> {
        if !self.batch.is_empty() {
            self.search.retain(&mut self.batch).await?;
            self.items.append(&mut self.batch);
        }
        Ok(())
    }

    async fn finish(mut self, scanned_files: usize, has_more_candidates: bool) -> io::Result<ThreadsPage> {
        self.flush().await?;
        let more_matches = self.items.len() > self.page_size;
        self.items.truncate(self.page_size);
        let next_cursor = if more_matches {
            build_next_cursor(&self.items, self.sort_key, self.canonical_created_at)
        } else if has_more_candidates {
            self.last_candidate
        } else {
            None
        };
        Ok(ThreadsPage {
            reached_scan_cap: !more_matches && next_cursor.is_some(),
            items: self.items,
            next_cursor,
            num_scanned_files: scanned_files,
        })
    }
}

pub(crate) async fn get_threads_in_root_by_summary(
    root: PathBuf,
    page_size: usize,
    cursor: Option<&Cursor>,
    sort_key: ThreadSortKey,
    config: ThreadListConfig<'_>,
    ascending: bool,
    path_filter: RolloutPathFilter<'_>,
) -> io::Result<ThreadsPage> {
    search_threads_in_root_by_summary(
        root, page_size, cursor, sort_key, config, ascending, path_filter, None::<&NoListingSearch>,
    ).await
}

#[expect(clippy::too_many_arguments, reason = "The search shares the normal filesystem traversal")]
pub(crate) async fn search_threads_in_root_by_summary<S: ListingSearch>(
    root: PathBuf,
    page_size: usize,
    cursor: Option<&Cursor>,
    sort_key: ThreadSortKey,
    config: ThreadListConfig<'_>,
    ascending: bool,
    path_filter: RolloutPathFilter<'_>,
    search: Option<&S>,
) -> io::Result<ThreadsPage> {
    let canonical_created_at = sort_key == ThreadSortKey::CreatedAt
        && cursor.is_none_or(Cursor::uses_canonical_created_at);
    let mut search = search.map(|search| SearchPage::new(search, page_size, sort_key, canonical_created_at));
    if !tokio::fs::try_exists(&root).await? {
        return Ok(ThreadsPage::default());
    }

    let provider_matcher = config
        .model_providers
        .and_then(|filters| ProviderMatcher::new(filters, config.default_provider));
    if sort_key == ThreadSortKey::CreatedAt && !canonical_created_at {
        return match config.layout {
            ThreadListLayout::NestedByDate => {
                traverse_directories_for_paths_created(
                    root,
                    page_size,
                    cursor.cloned(),
                    config.allowed_sources,
                    provider_matcher.as_ref(),
                    config.cwd_filters,
                    config.default_provider,
                    config.include_empty_preview,
                    ascending,
                    path_filter,
                    search,
                )
                .await
            }
            ThreadListLayout::Flat => {
                traverse_flat_paths_created(
                    root,
                    page_size,
                    cursor.cloned(),
                    config.allowed_sources,
                    provider_matcher.as_ref(),
                    config.cwd_filters,
                    config.default_provider,
                    config.include_empty_preview,
                    ascending,
                    path_filter,
                    search,
                )
                .await
            }
        };
    }
    let candidate_limit = search.as_ref().map_or(page_size, |search| search.remaining);
    let mut scanned_files = 0usize;
    let anchor = cursor.map(ListingAnchor::from_cursor);
    let mut selection = SummaryPageSelection {
        page_size: candidate_limit,
        sort_key,
        ascending,
        anchor,
        config: &config,
        provider_matcher: provider_matcher.as_ref(),
        keyed_items: Vec::new(),
        next_ordinal: 0,
    };

    // Canonical CreatedAt and RecencyAt cannot prune by filename. Hydrate
    // every candidate, keeping only a bounded ordered page. Preserve the
    // warm-before-cold path when a summary must be read before cache eviction.
    if (canonical_created_at || sort_key == ThreadSortKey::RecencyAt)
        && !crate::metadata::cached_summary_paths(config.default_provider)
            .iter()
            .any(|path| path.starts_with(&root))
    {
        walk_listing_rollout_files(
            &root,
            config.layout,
            &mut scanned_files,
            &mut FilteredRolloutVisitor {
                visitor: &mut selection,
                path_filter,
            },
        )
        .await?;
        return finish_summary_search(selection.finish(scanned_files), search).await;
    }

    // Preserve early anchor pruning for the descending UpdatedAt fast path.
    let desc_anchor = if sort_key == ThreadSortKey::UpdatedAt && !ascending {
        anchor
    } else {
        None
    };
    let mut candidates = collect_updated_candidates(
        &root,
        config.layout,
        &mut scanned_files,
        desc_anchor,
        path_filter,
    )
    .await?;
    // For UpdatedAt with representable mtimes the physical key cannot be changed
    // by summary hydration. Missing/unrepresentable mtimes still use the full
    // summary sort. The stored mtimes are UTC, so an RFC3339 round trip preserves
    // the timestamp exactly; a second catalog of converted keys is unnecessary.
    if sort_key == ThreadSortKey::UpdatedAt
        && candidates
            .iter()
            .all(|candidate| candidate.updated_at.and_then(format_rfc3339).is_some())
    {
        let candidates = prepare_listing_candidates(candidates, move |candidates| {
            candidates.retain(|candidate| {
                !candidate.updated_at.is_some_and(|ts| {
                    anchor.is_some_and(|anchor| anchor.should_skip(ts, candidate.id, ascending))
                })
            });
            if ascending {
                candidates.sort_unstable_by_key(|candidate| {
                    (candidate.updated_at, candidate.id, candidate.ordinal)
                });
            } else {
                candidates.sort_unstable_by_key(|candidate| {
                    (Reverse(candidate.updated_at), Reverse(candidate.id), candidate.ordinal)
                });
            }
        })
        .await?;
        let mut items = Vec::with_capacity(page_size.min(candidates.len()));
        let mut more_matches_available = false;
        for candidate in candidates {
            if let Some(item) = build_thread_item(
                candidate.path,
                config.allowed_sources,
                provider_matcher.as_ref(),
                config.cwd_filters,
                candidate.updated_at.and_then(format_rfc3339),
                config.default_provider,
                config.include_empty_preview,
            )
            .await
            {
                if let Some(search) = search.as_mut() {
                    if search.push(item).await? {
                        more_matches_available = true;
                        break;
                    }
                    continue;
                }
                // Probe the next *matching* summary so filtering/damaged files
                // cannot manufacture a next-page cursor.
                if items.len() == page_size {
                    more_matches_available = true;
                    break;
                }
                items.push(item);
            }
        }
        if let Some(search) = search {
            return search.finish(scanned_files, more_matches_available).await;
        }
        let next_cursor = more_matches_available
            .then(|| build_next_cursor(&items, sort_key, false))
            .flatten();
        return Ok(ThreadsPage {
            items,
            next_cursor,
            num_scanned_files: scanned_files,
            reached_scan_cap: false,
        });
    }

    if sort_key == ThreadSortKey::RecencyAt {
        let hinted_paths = crate::metadata::cached_summary_paths(config.default_provider);
        // Yield the preferred entries in scan order and leave the cold
        // entries in the same allocation and relative order.
        for candidate in candidates.extract_if(.., |candidate| hinted_paths.contains(&candidate.path))
        {
            selection
                .consider(candidate.path, candidate.updated_at, candidate.ordinal)
                .await;
        }
    }
    for candidate in candidates {
        selection
            .consider(candidate.path, candidate.updated_at, candidate.ordinal)
            .await;
    }
    finish_summary_search(selection.finish(scanned_files), search).await
}

async fn finish_summary_search<S: ListingSearch>(
    page: ThreadsPage,
    search: Option<SearchPage<'_, S>>,
) -> io::Result<ThreadsPage> {
    let Some(mut search) = search else {
        return Ok(page);
    };
    let mut more = page.next_cursor.is_some();
    for item in page.items {
        if search.push(item).await? {
            more = true;
            break;
        }
    }
    search.finish(page.num_scanned_files, more).await
}

struct SummaryPageSelection<'a, 'config> {
    page_size: usize,
    sort_key: ThreadSortKey,
    ascending: bool,
    anchor: Option<ListingAnchor>,
    config: &'a ThreadListConfig<'config>,
    provider_matcher: Option<&'a ProviderMatcher<'config>>,
    keyed_items: Vec<((OffsetDateTime, Uuid), usize, ThreadItem)>,
    next_ordinal: usize,
}

impl SummaryPageSelection<'_, '_> {
    async fn consider(&mut self, path: PathBuf, updated_at: Option<OffsetDateTime>, ordinal: usize) {
        let Some(item) = build_thread_item(
            path,
            self.config.allowed_sources,
            self.provider_matcher,
            self.config.cwd_filters,
            updated_at.and_then(format_rfc3339),
            self.config.default_provider,
            self.config.include_empty_preview,
        )
        .await
        else {
            return;
        };
        let Some((ts, id)) = thread_item_sort_key(&item, self.sort_key) else {
            return;
        };
        if self
            .anchor
            .is_some_and(|anchor| anchor.should_skip(ts, id, self.ascending))
        {
            return;
        }

        self.keyed_items.push(((ts, id), ordinal, item));
        // Keep the page plus its exact "more" probe. The scan ordinal makes
        // the sort total even when multiple copies share a timestamp and UUID.
        let retain = self.page_size.saturating_add(1);
        if self.keyed_items.len() >= retain.saturating_mul(2).max(RECENCY_COMPACTION_FLOOR) {
            self.sort_items();
            self.keyed_items.truncate(retain);
        }
    }

    fn sort_items(&mut self) {
        if self.ascending {
            self.keyed_items
                .sort_unstable_by_key(|(key, ordinal, _)| (*key, *ordinal));
        } else if self.sort_key == ThreadSortKey::UpdatedAt {
            self.keyed_items
                .sort_unstable_by_key(|(key, ordinal, _)| (Reverse(*key), *ordinal));
        } else {
            self.keyed_items
                .sort_unstable_by_key(|(key, ordinal, _)| (Reverse(*key), Reverse(*ordinal)));
        }
    }

    fn finish(mut self, scanned_files: usize) -> ThreadsPage {
        self.sort_items();
        let more_matches_available = self.keyed_items.len() > self.page_size;
        self.keyed_items.truncate(self.page_size);
        let items = self
            .keyed_items
            .into_iter()
            .map(|(_, _, item)| item)
            .collect::<Vec<_>>();
        let next_cursor = more_matches_available
            .then(|| build_next_cursor(&items, self.sort_key, self.sort_key == ThreadSortKey::CreatedAt))
            .flatten();
        ThreadsPage {
            items,
            next_cursor,
            num_scanned_files: scanned_files,
            reached_scan_cap: false,
        }
    }
}

impl RolloutFileVisitor for SummaryPageSelection<'_, '_> {
    async fn visit(&mut self, _ts: OffsetDateTime, _id: Uuid, path: PathBuf) -> ControlFlow<()> {
        let ordinal = self.next_ordinal;
        self.next_ordinal += 1;
        let updated_at = file_modified_time(&path).await.unwrap_or(None);
        self.consider(path, updated_at, ordinal).await;
        ControlFlow::Continue(())
    }
}

/// Walk the rollout directory tree in reverse chronological order and
/// collect items until the page fills or the scan cap is hit.
///
/// Ordering comes from directory/filename sorting, so created_at is derived
/// from the filename timestamp. Pagination is handled by the anchor cursor
/// so we resume strictly after the last returned `(ts, id)` pair.
#[expect(
    clippy::too_many_arguments,
    reason = "Keep the traversal arguments aligned with the existing pagination and filter inputs"
)]
async fn traverse_directories_for_paths_created<S: ListingSearch>(
    root: PathBuf,
    page_size: usize,
    anchor: Option<Cursor>,
    allowed_sources: &[SessionSource],
    provider_matcher: Option<&ProviderMatcher<'_>>,
    cwd_filters: Option<&[PathBuf]>,
    default_provider: &str,
    include_empty_preview: bool,
    ascending: bool,
    path_filter: RolloutPathFilter<'_>,
    search: Option<SearchPage<'_, S>>,
) -> io::Result<ThreadsPage> {
    let mut items: Vec<ThreadItem> = Vec::with_capacity(page_size);
    let mut scanned_files = 0usize;
    let mut more_matches_available = false;
    let mut visitor = FilesByCreatedAtVisitor {
        items: &mut items,
        page_size,
        more_matches_available,
        search,
        search_error: None,
        allowed_sources,
        provider_matcher,
        cwd_filters,
        default_provider,
        include_empty_preview,
    };
    walk_rollout_files(
        &root,
        &mut scanned_files,
        &mut FilteredRolloutVisitor {
            visitor: &mut visitor,
            path_filter,
        },
        ascending,
        anchor.as_ref(),
    )
    .await?;
    more_matches_available = visitor.more_matches_available;
    if let Some(error) = visitor.search_error {
        return Err(error);
    }
    if let Some(search) = visitor.search {
        return search.finish(scanned_files, more_matches_available).await;
    }

    let next = if more_matches_available {
        build_next_cursor(&items, ThreadSortKey::CreatedAt, false)
    } else {
        None
    };
    Ok(ThreadsPage {
        items,
        next_cursor: next,
        num_scanned_files: scanned_files,
        reached_scan_cap: false,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "Keep the traversal arguments aligned with the existing pagination and filter inputs"
)]
async fn traverse_flat_paths_created<S: ListingSearch>(
    root: PathBuf,
    page_size: usize,
    anchor: Option<Cursor>,
    allowed_sources: &[SessionSource],
    provider_matcher: Option<&ProviderMatcher<'_>>,
    cwd_filters: Option<&[PathBuf]>,
    default_provider: &str,
    include_empty_preview: bool,
    ascending: bool,
    path_filter: RolloutPathFilter<'_>,
    mut search: Option<SearchPage<'_, S>>,
) -> io::Result<ThreadsPage> {
    let mut items: Vec<ThreadItem> = Vec::with_capacity(page_size);
    let mut scanned_files = 0usize;
    let mut more_matches_available = false;

    let mut files = FlatCreatedCandidates {
        paths: Vec::new(),
        anchor: anchor.as_ref().map(ListingAnchor::from_cursor),
        ascending,
    };
    walk_flat_rollout_files(
        &root,
        &mut scanned_files,
        &mut FilteredRolloutVisitor {
            visitor: &mut files,
            path_filter,
        },
    )
    .await?;
    let paths = prepare_listing_candidates(files.paths, move |paths| {
        paths.sort_unstable_by_key(|(key, _)| *key);
        if ascending {
            paths.reverse();
        }
    })
    .await?;
    for (_, path) in paths {
        if page_size == 0 {
            break;
        }
        let updated_at = file_modified_time(&path)
            .await
            .unwrap_or(None)
            .and_then(format_rfc3339);
        if let Some(item) = build_thread_item(
            path,
            allowed_sources,
            provider_matcher,
            cwd_filters,
            updated_at,
            default_provider,
            include_empty_preview,
        )
        .await
        {
            if let Some(search) = search.as_mut() {
                if search.push(item).await? {
                    more_matches_available = true;
                    break;
                }
                continue;
            }
            if items.len() == page_size {
                more_matches_available = true;
                break;
            }
            items.push(item);
        }
    }

    if let Some(search) = search {
        return search.finish(scanned_files, more_matches_available).await;
    }
    let next = if more_matches_available {
        build_next_cursor(&items, ThreadSortKey::CreatedAt, false)
    } else {
        None
    };
    Ok(ThreadsPage {
        items,
        next_cursor: next,
        num_scanned_files: scanned_files,
        reached_scan_cap: false,
    })
}

/// Pagination cursor token format: an RFC3339 timestamp with an optional thread ID tie-breaker.
pub fn parse_cursor(token: &str) -> Option<Cursor> {
    let canonical = token.strip_prefix(Cursor::CANONICAL_CREATED_AT_PREFIX);
    let position = canonical.unwrap_or(token);
    let (timestamp, id) = match position.rsplit_once('|') {
        Some((timestamp, id)) => (timestamp, Some(ThreadId::from_string(id).ok()?)),
        None => (position, None),
    };

    let ts = OffsetDateTime::parse(timestamp, &Rfc3339)
        .ok()
        .or_else(|| {
            let format: &[FormatItem] =
                format_description!("[year]-[month]-[day]T[hour]-[minute]-[second]");
            PrimitiveDateTime::parse(timestamp, format)
                .ok()
                .map(PrimitiveDateTime::assume_utc)
        })?;

    Some(Cursor { ts, id, canonical_created_at: canonical.is_some() })
}

fn build_next_cursor(
    items: &[ThreadItem],
    sort_key: ThreadSortKey,
    canonical_created_at: bool,
) -> Option<Cursor> {
    let item = items.last()?;
    let (timestamp, id) = if sort_key == ThreadSortKey::CreatedAt && !canonical_created_at {
        parse_timestamp_uuid_from_filename(item.path.file_name()?.to_str()?)?
    } else {
        thread_item_sort_key(item, sort_key)?
    };
    let mut cursor = Cursor::with_thread_id(timestamp, ThreadId::from_string(&id.to_string()).ok()?);
    cursor.canonical_created_at = canonical_created_at;
    Some(cursor)
}

pub(crate) fn thread_item_sort_key(
    item: &ThreadItem,
    sort_key: ThreadSortKey,
) -> Option<(OffsetDateTime, Uuid)> {
    let file_name = item.path.file_name()?.to_str()?;
    let (created_at, id) = parse_timestamp_uuid_from_filename(file_name)?;
    let timestamp = match sort_key {
        ThreadSortKey::CreatedAt => item.created_at.as_deref()
            .and_then(|timestamp| OffsetDateTime::parse(timestamp, &Rfc3339).ok())
            .unwrap_or(created_at),
        ThreadSortKey::UpdatedAt => {
            let updated_at = item.updated_at.as_deref().or(item.created_at.as_deref())?;
            OffsetDateTime::parse(updated_at, &Rfc3339).ok()?
        }
        ThreadSortKey::RecencyAt => {
            let recency_at = item
                .recency_at
                .as_deref()
                .or(item.updated_at.as_deref())
                .or(item.created_at.as_deref())?;
            OffsetDateTime::parse(recency_at, &Rfc3339).ok()?
        }
    };
    Some((timestamp, id))
}

async fn build_thread_item(
    path: PathBuf,
    allowed_sources: &[SessionSource],
    provider_matcher: Option<&ProviderMatcher<'_>>,
    cwd_filters: Option<&[PathBuf]>,
    updated_at: Option<String>,
    default_provider: &str,
    include_empty_preview: bool,
) -> Option<ThreadItem> {
    // Read head and detect preview-bearing events; goal previews can appear before
    // the first normal user message.
    let summary = read_head_summary(&path, default_provider, /*require_strict*/ false)
        .await
        .unwrap_or_default();
    if !allowed_sources.is_empty()
        && !summary
            .source
            .as_ref()
            .is_some_and(|source| allowed_sources.contains(source))
    {
        return None;
    }
    if let Some(matcher) = provider_matcher
        && !matcher.matches(summary.model_provider.as_deref())
    {
        return None;
    }
    if let Some(cwd_filters) = cwd_filters
        && !summary.cwd.as_ref().is_some_and(|cwd| {
            cwd_filters
                .iter()
                .any(|filter| path_utils::paths_match_after_normalization(cwd, filter))
        })
    {
        return None;
    }
    thread_item_from_summary(path, summary, updated_at, include_empty_preview)
}

fn thread_item_from_summary(
    path: PathBuf,
    summary: HeadTailSummary,
    updated_at: Option<String>,
    include_empty_preview: bool,
) -> Option<ThreadItem> {
    // A damaged metadata payload can still leave a filename identity and
    // useful history. Do not fabricate missing creation-only metadata.
    if (summary.saw_session_meta && (include_empty_preview || summary.preview.is_some()))
        || (!summary.saw_session_meta && summary.thread_id.is_some())
    {
        let HeadTailSummary {
            saw_session_meta: _,
            thread_id,
            first_user_message,
            preview,
            cwd,
            git_branch,
            git_sha,
            git_origin_url,
            source,
            history_mode,
            parent_thread_id,
            agent_nickname,
            agent_role,
            model_provider,
            cli_version,
            created_at,
            recency_at,
        } = summary;
        let summary_updated_at = updated_at.or_else(|| created_at.clone());
        return Some(ThreadItem {
            path,
            thread_id,
            first_user_message,
            title: None,
            preview,
            cwd,
            git_branch,
            git_sha,
            git_origin_url,
            source,
            history_mode,
            parent_thread_id,
            agent_nickname,
            agent_role,
            model_provider,
            cli_version,
            created_at,
            recency_at: recency_at.or_else(|| summary_updated_at.clone()),
            updated_at: summary_updated_at,
        });
    }
    None
}

/// Read a single rollout file into the same summary item shape used by thread listing.
///
/// This is for callers that already resolved a rollout path and need the same
/// metadata/preview extraction as list operations without scanning the whole
/// sessions tree.
pub async fn read_thread_item_from_rollout(path: PathBuf) -> Option<ThreadItem> {
    read_single_thread_item(path, /*include_empty_preview*/ false)
        .await
        .ok()
        .flatten()
}

/// Read the full summary for a known thread file even before its first preview.
pub async fn read_thread_item_from_rollout_including_empty_preview(
    path: PathBuf,
) -> Option<ThreadItem> {
    try_read_thread_item_from_rollout_including_empty_preview(path)
        .await
        .ok()
        .flatten()
}

/// Read the summary for a resolved rollout, retaining failures from the summary scan.
///
/// A successful scan without a summary is distinct from an error. Recoverable
/// records and an empty preview keep the same projection as the lenient reader.
pub async fn try_read_thread_item_from_rollout_including_empty_preview(
    path: PathBuf,
) -> io::Result<Option<ThreadItem>> {
    read_single_thread_item(path, /*include_empty_preview*/ true).await
}

async fn read_single_thread_item(
    path: PathBuf,
    include_empty_preview: bool,
) -> io::Result<Option<ThreadItem>> {
    let updated_at = file_modified_time(&path)
        .await
        .ok()
        .flatten()
        .and_then(format_rfc3339);
    let summary = read_head_summary(&path, /*default_provider*/ "", /*require_strict*/ true).await?;
    Ok(thread_item_from_summary(
        path,
        summary,
        updated_at,
        include_empty_preview,
    ))
}

/// Refresh an indexed thread's preview without replaying its settings/history.
/// Keep the same preview window as summary extraction and verify its identity.
pub async fn read_thread_preview_from_rollout(path: &Path) -> io::Result<Option<(ThreadId, String)>> {
    let mut lines = compression::open_rollout_line_reader(path).await?;
    lines.exclude_context_replay();
    let mut thread_id = None;
    let mut preview = None;
    let mut record = 0;
    while record < HEAD_RECORD_LIMIT + USER_EVENT_SCAN_LIMIT {
        let Some(line) = lines.next_line().await? else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        record += 1;
        if is_inline_context_replay(trimmed) {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else { continue };
        if thread_id.is_none() {
            crate::recorder::reject_unknown_thread_history_mode(&value)?;
        }
        let Ok(line) = RolloutLine::from_json_value(value) else { continue };
        match line.item {
            RolloutItem::SessionMeta(meta) if thread_id.is_none() => thread_id = Some(meta.meta.id),
            RolloutItem::EventMsg(event) if preview.is_none()
                && (record <= HEAD_RECORD_LIMIT || thread_id.is_some()) => {
                preview = event_msg_preview(&event);
            }
            _ => {}
        }
        if let (Some(id), Some(preview)) = (thread_id, preview.as_ref()) {
            return Ok(Some((id, preview.clone())));
        }
    }
    Ok(None)
}

/// Collects immediate subdirectories of `parent`, parses their (string) names with `parse`,
/// and returns them sorted descending by the parsed key.
async fn collect_dirs_desc<T, F>(parent: &Path, parse: F) -> io::Result<Vec<(T, PathBuf)>>
where
    T: Ord + Copy,
    F: Fn(&str) -> Option<T>,
{
    let mut dir = tokio::fs::read_dir(parent).await?;
    let mut vec: Vec<(T, PathBuf)> = Vec::new();
    while let Some(entry) = dir.next_entry().await? {
        if entry
            .file_type()
            .await
            .map(|ft| ft.is_dir())
            .unwrap_or(false)
            && let Some(s) = entry.file_name().to_str()
            && let Some(v) = parse(s)
        {
            vec.push((v, entry.path()));
        }
    }
    vec.sort_by_key(|(v, _)| Reverse(*v));
    Ok(vec)
}

type FlatCreatedKey = (Reverse<OffsetDateTime>, Reverse<Uuid>, usize);

struct FlatCreatedCandidates {
    paths: Vec<(FlatCreatedKey, PathBuf)>,
    anchor: Option<ListingAnchor>,
    ascending: bool,
}

impl RolloutFileVisitor for FlatCreatedCandidates {
    async fn visit(&mut self, ts: OffsetDateTime, id: Uuid, path: PathBuf) -> ControlFlow<()> {
        if !self
            .anchor
            .is_some_and(|anchor| anchor.should_skip(ts, id, self.ascending))
        {
            // The scan ordinal preserves the old stable tie order without
            // allocating the sort's catalog-sized scratch space.
            self.paths
                .push(((Reverse(ts), Reverse(id), self.paths.len()), path));
        }
        ControlFlow::Continue(())
    }
}

async fn walk_flat_rollout_files(
    root: &Path,
    scanned_files: &mut usize,
    visitor: &mut impl RolloutFileVisitor,
) -> io::Result<()> {
    let mut dir = tokio::fs::read_dir(root).await?;
    while let Some(entry) = dir.next_entry().await? {
        if !entry
            .file_type()
            .await
            .map(|ft| ft.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        let Some(rollout_file) = compression::RolloutFile::from_path_async(entry.path()).await
        else {
            continue;
        };
        let Some((ts, id)) = parse_timestamp_uuid_from_filename(rollout_file.plain_file_name())
        else {
            continue;
        };
        let path = rollout_file.into_path();
        if !visitor.includes(&path) {
            continue;
        }
        *scanned_files += 1;
        if let ControlFlow::Break(()) = visitor.visit(ts, id, path).await {
            break;
        }
    }
    Ok(())
}

async fn collect_rollout_day_files(
    day_path: &Path,
    anchor: Option<ListingAnchor>,
    ascending: bool,
) -> io::Result<Vec<(OffsetDateTime, Uuid, PathBuf)>> {
    let mut dir = tokio::fs::read_dir(day_path).await?;
    let mut day_files = Vec::new();
    while let Some(entry) = dir.next_entry().await? {
        // The filename owns the cursor key. Reject excluded files before
        // probing their type or compressed sibling, even in misplaced folders.
        let name = entry.file_name();
        let Some((ts, id)) = name.to_str().and_then(parse_timestamp_uuid_from_filename) else {
            continue;
        };
        if anchor.is_some_and(|anchor| anchor.should_skip(ts, id, ascending))
            || !entry
                .file_type()
                .await
                .map(|kind| kind.is_file())
                .unwrap_or(false)
        {
            continue;
        }
        if let Some(file) = compression::RolloutFile::from_path_async(entry.path()).await {
            day_files.push((ts, id, file.into_path()));
        }
    }
    Ok(day_files)
}

pub(crate) fn parse_timestamp_uuid_from_filename(name: &str) -> Option<(OffsetDateTime, Uuid)> {
    // Expected: rollout-YYYY-MM-DDThh-mm-ss-<uuid>.jsonl[.zst]
    let name = compression::parse_rollout_file_name(name)?;
    let core = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;

    // Scan from the right for a '-' such that the suffix parses as a UUID.
    let (sep_idx, uuid) = core
        .match_indices('-')
        .rev()
        .find_map(|(i, _)| Uuid::parse_str(&core[i + 1..]).ok().map(|u| (i, u)))?;

    let ts_str = &core[..sep_idx];
    let format: &[FormatItem] =
        format_description!("[year]-[month]-[day]T[hour]-[minute]-[second]");
    let ts = PrimitiveDateTime::parse(ts_str, format).ok()?.assume_utc();
    Some((ts, uuid))
}

impl ThreadItem {
    /// The CreatedAt key used by a filesystem listing. Missing or invalid
    /// canonical metadata falls back to the same physical cursor used for
    /// damaged rollouts. Legacy cursor chains always use the physical key.
    pub fn created_at_scan_key(&self, canonical: bool) -> Option<String> {
        if canonical {
            let (timestamp, _) = thread_item_sort_key(self, ThreadSortKey::CreatedAt)?;
            return format_rfc3339(timestamp);
        }
        rollout_created_at_key(&self.path)
    }

    /// Resume a filesystem CreatedAt page using the same timestamp and
    /// filename identity used by the ordering walk.
    pub fn created_at_scan_cursor(&self, canonical: bool) -> Option<Cursor> {
        build_next_cursor(std::slice::from_ref(self), ThreadSortKey::CreatedAt, canonical)
    }
}

/// The legacy physical CreatedAt scanner key, not the canonical header timestamp.
pub fn rollout_created_at_key(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let (timestamp, _) = parse_timestamp_uuid_from_filename(name)?;
    format_rfc3339(timestamp)
}

struct ThreadCandidate {
    path: PathBuf,
    id: Uuid,
    updated_at: Option<OffsetDateTime>,
    ordinal: usize,
}

// Keep aggregate catalog sorting out of the request executor without copying
// the catalog. For small catalogs, avoid a blocking-task hop.
async fn prepare_listing_candidates<T: Send + 'static>(
    mut candidates: Vec<T>,
    prepare: impl FnOnce(&mut Vec<T>) + Send + 'static,
) -> io::Result<Vec<T>> {
    const INLINE_CANDIDATES: usize = 256;
    if candidates.len() <= INLINE_CANDIDATES {
        prepare(&mut candidates);
        return Ok(candidates);
    }
    tokio::task::spawn_blocking(move || {
        prepare(&mut candidates);
        candidates
    })
    .await
    .map_err(io::Error::other)
}

async fn collect_updated_candidates(
    root: &Path,
    layout: ThreadListLayout,
    scanned_files: &mut usize,
    desc_anchor: Option<ListingAnchor>,
    path_filter: RolloutPathFilter<'_>,
) -> io::Result<Vec<ThreadCandidate>> {
    let mut visitor = FilesByUpdatedAtVisitor {
        candidates: Vec::new(),
        desc_anchor,
    };
    walk_listing_rollout_files(
        root,
        layout,
        scanned_files,
        &mut FilteredRolloutVisitor {
            visitor: &mut visitor,
            path_filter,
        },
    )
    .await?;
    Ok(visitor.candidates)
}

async fn walk_listing_rollout_files(
    root: &Path,
    layout: ThreadListLayout,
    scanned_files: &mut usize,
    visitor: &mut impl RolloutFileVisitor,
) -> io::Result<()> {
    match layout {
        ThreadListLayout::NestedByDate => {
            walk_rollout_files(root, scanned_files, visitor, false, None).await
        }
        ThreadListLayout::Flat => walk_flat_rollout_files(root, scanned_files, visitor).await,
    }
}

async fn walk_rollout_files(
    root: &Path,
    scanned_files: &mut usize,
    visitor: &mut impl RolloutFileVisitor,
    ascending: bool,
    anchor: Option<&Cursor>,
) -> io::Result<()> {
    let anchor = anchor.map(ListingAnchor::from_cursor);
    let mut year_dirs = collect_dirs_desc(root, |s| s.parse::<u16>().ok()).await?;
    if ascending {
        year_dirs.reverse();
    }

    'outer: for (_year, year_path) in year_dirs.iter() {
        let mut month_dirs = collect_dirs_desc(year_path, |s| s.parse::<u8>().ok()).await?;
        if ascending {
            month_dirs.reverse();
        }
        for (_month, month_path) in month_dirs.iter() {
            let mut day_dirs = collect_dirs_desc(month_path, |s| s.parse::<u8>().ok()).await?;
            if ascending {
                day_dirs.reverse();
            }
            for (_day, day_path) in day_dirs.iter() {
                let mut day_files = collect_rollout_day_files(day_path, anchor, ascending).await?;
                day_files.retain(|(_ts, _id, path)| visitor.includes(path));
                let day_files = prepare_listing_candidates(day_files, move |files| {
                    // Preserve the stable order for duplicate physical copies.
                    files.sort_by_key(|(ts, id, _path)| (Reverse(*ts), Reverse(*id)));
                    if ascending {
                        files.reverse();
                    }
                })
                .await?;
                for (ts, id, path) in day_files {
                    *scanned_files += 1;
                    if let ControlFlow::Break(()) = visitor.visit(ts, id, path).await {
                        break 'outer;
                    }
                }
            }
        }
    }

    Ok(())
}

struct ProviderMatcher<'a> {
    filters: &'a [String],
    matches_default_provider: bool,
}

impl<'a> ProviderMatcher<'a> {
    fn new(filters: &'a [String], default_provider: &'a str) -> Option<Self> {
        if filters.is_empty() {
            return None;
        }

        let matches_default_provider = filters.iter().any(|provider| provider == default_provider);
        Some(Self {
            filters,
            matches_default_provider,
        })
    }

    fn matches(&self, session_provider: Option<&str>) -> bool {
        match session_provider {
            Some(provider) => self.filters.iter().any(|candidate| candidate == provider),
            None => self.matches_default_provider,
        }
    }
}

struct HeadSummaryProjection {
    summary: HeadTailSummary,
    canonical_session_id: Option<codex_protocol::SessionId>,
    settings_reducer: PersistedThreadSettingsReducer,
}

impl HeadSummaryProjection {
    fn new() -> Self {
        Self {
            summary: HeadTailSummary::default(),
            canonical_session_id: None,
            settings_reducer: PersistedThreadSettingsReducer::default(),
        }
    }

    fn observe(&mut self, item: &RolloutItem) {
        let summary = &mut self.summary;
        self.settings_reducer.apply_item(item);
        if let Some(recency_at) =
            codex_state::latest_rollout_recency_at(std::slice::from_ref(item))
        {
            summary.recency_at =
                Some(recency_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
        }
        // A late first message still makes the thread nonempty. The bounded
        // preview-only probe is separate from this full summary scan.
        let may_collect_preview = summary.preview.is_none() || summary.first_user_message.is_none();

        match item {
            RolloutItem::SessionMeta(session_meta_line) => {
                if !summary.saw_session_meta {
                    summary.source = Some(session_meta_line.meta.source.clone());
                    summary.history_mode = session_meta_line.meta.history_mode;
                    summary.parent_thread_id = session_meta_line.meta.parent_thread_id;
                    summary.agent_nickname = session_meta_line.meta.agent_nickname.clone();
                    summary.agent_role = session_meta_line.meta.agent_role.clone();
                    summary.model_provider = session_meta_line.meta.model_provider.clone();
                    summary.thread_id = Some(session_meta_line.meta.id);
                    summary.cwd = Some(session_meta_line.meta.cwd.clone());
                    summary.cli_version = Some(session_meta_line.meta.cli_version.clone());
                    summary.created_at = Some(session_meta_line.meta.timestamp.clone());
                    self.canonical_session_id = Some(session_meta_line.meta.session_id);
                    summary.saw_session_meta = true;
                }
                // The first record owns creation identity. Later Git
                // snapshots for that same session replace the full tuple,
                // including explicit clears. Missing Git is not a clear.
                if summary.thread_id == Some(session_meta_line.meta.id)
                    && self.canonical_session_id == Some(session_meta_line.meta.session_id)
                    && let Some(git) = &session_meta_line.git
                {
                    summary.git_branch = git.branch.clone();
                    summary.git_sha = git.commit_hash.as_ref().map(|sha| sha.0.clone());
                    summary.git_origin_url = git.repository_url.clone();
                }
            }
            RolloutItem::ToolManifest(_) => {}
            RolloutItem::SamplingBoundary(_) | RolloutItem::ReasoningGeneration(_) | RolloutItem::ContextReplay { .. } | RolloutItem::SessionDiagnostics(_) => {}
            RolloutItem::ResponseItem(_) | RolloutItem::InterAgentCommunication(_) => {
                // A listing requires SessionMeta, which supplies the canonical created_at.
            }
            RolloutItem::InterAgentCommunicationMetadata { .. } => {}
            RolloutItem::TurnContext(_) => {
                // Not included in `head`; skip.
            }
            RolloutItem::WorldState(_) | RolloutItem::AdditionalContextState { .. } => {
                // Not included in `head`; skip.
            }
            RolloutItem::Compacted(_) => {
                // Not included in `head`; skip.
            }
            RolloutItem::EventMsg(ev) => {
                if may_collect_preview && let Some(preview) = event_msg_preview(ev) {
                    // Legacy rollouts persist UserMessage while paginated rollouts persist
                    // ItemCompleted(UserMessage), so summaries must recognize both formats.
                    let is_user_message = match ev {
                        EventMsg::UserMessage(_) => true,
                        EventMsg::ItemCompleted(event) => {
                            matches!(&event.item, TurnItem::UserMessage(_))
                        }
                        _ => false,
                    };
                    if summary.preview.is_none() {
                        summary.preview = Some(preview.clone());
                    }
                    if is_user_message && summary.first_user_message.is_none() {
                        summary.first_user_message = Some(preview);
                    }
                }
            }
        }
    }

    fn finish(
        self, path: &Path, thread_id: Option<ThreadId>, parse_errors: usize,
    ) -> HeadTailSummary {
        let mut summary = self.summary;
        if !summary.saw_session_meta && parse_errors > 0 {
            summary.thread_id = thread_id;
            summary.created_at = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(parse_timestamp_uuid_from_filename)
                .and_then(|(created_at, _)| format_rfc3339(created_at));
        }
        let settings = self.settings_reducer.into_settings();
        if let Some(model_provider) = settings.model_provider_id {
            summary.model_provider = Some(model_provider);
        }
        if let Some(environments) = settings.environments {
            summary.cwd = Some(environments.legacy_fallback_cwd.into_path_buf());
        }

        summary
    }
}

/// The fallback summary and operational history projected from one decoded rollout.
pub struct RolloutHistoryWithSummary {
    pub summary: Option<ThreadItem>,
    pub items: Vec<RolloutItem>,
    pub thread_id: Option<ThreadId>,
    pub payload_versions: Vec<crate::PayloadDependencyVersion>,
    pub diagnostic_origins: codex_protocol::protocol::DiagnosticOrigins,
}

pub async fn load_rollout_history_with_summary(
    path: PathBuf,
    capture_payload_versions: bool,
) -> io::Result<RolloutHistoryWithSummary> {
    let updated_at = file_modified_time(&path)
        .await
        .ok()
        .flatten()
        .and_then(format_rfc3339);
    let mut projection = HeadSummaryProjection::new();
    let (items, thread_id, parse_errors, payload_versions, diagnostic_origins) =
        crate::recorder::RolloutRecorder::load_rollout_items_observed(
            &path,
            capture_payload_versions,
            true,
            |item, _| projection.observe(item),
        )
        .await?;
    let summary = projection.finish(&path, thread_id, parse_errors);
    Ok(RolloutHistoryWithSummary {
        summary: thread_item_from_summary(path, summary, updated_at, /*include_empty_preview*/ true),
        items,
        thread_id,
        payload_versions,
        diagnostic_origins,
    })
}

async fn read_head_summary(
    path: &Path,
    default_provider: &str,
    require_strict: bool,
) -> io::Result<HeadTailSummary> {
    let guard = crate::metadata::extraction_cache_guard(path, default_provider).await;
    if let Some(summary) = crate::metadata::cached_head_summary(&guard, require_strict).await {
        return Ok(summary);
    }

    let mut projection = HeadSummaryProjection::new();
    let (
        projection,
        accumulator,
        thread_id,
        parse_errors,
        unresolved_payloads,
        guard,
        payload_versions,
    ) = if require_strict {
        // A known-path read retains operational errors even after a valid
        // header. A selective catalog projection cannot certify this read.
        let mut accumulator = RolloutMetadataAccumulator::default();
        let (thread_id, parse_errors, _, unresolved_payloads, payload_versions) =
            RolloutRecorder::for_each_rollout_item_with_versions_inner(
                path,
                false,
                true,
                /*exclude_context_replay*/ true,
                |item, _| {
                    projection.observe(&item);
                    accumulator.push(item, path, default_provider);
                },
            )
            .await?;
        (
            projection,
            accumulator,
            thread_id,
            parse_errors,
            unresolved_payloads,
            guard,
            payload_versions,
        )
    } else {
        // Scan to EOF for later settings, Git and recency, but reuse the
        // metadata projection's classification before accumulating bodies.
        let (stop, _scope) = crate::metadata::BackfillReadStop::for_request();
        let path = path.to_path_buf();
        let default_provider = default_provider.to_owned();
        let (projection, scan) = tokio::task::spawn_blocking(move || {
            let scan = crate::metadata::scan_rollout_metadata(
                &path,
                &default_provider,
                /*populate_cache*/ true,
                Some(&stop),
                /*tolerate_unknown_record_types*/ true,
                |item, _| projection.observe(item),
            )?;
            Ok::<_, io::Error>((projection, scan))
        })
        .await
        .map_err(io::Error::other)??;
        (
            projection,
            scan.accumulator,
            scan.thread_id,
            scan.parse_errors,
            scan.unresolved_payloads,
            scan.cache_guard,
            scan.payload_versions,
        )
    };

    let summary = projection.finish(path, thread_id, parse_errors);
    let mut outcome = accumulator
        .finish(path, default_provider, parse_errors)
        .await
        .map_err(io::Error::other)?;
    outcome.unresolved_payloads = unresolved_payloads;
    // Failure in a dependency required only by the strict reader cannot
    // invalidate a catalog summary that does not consume that dependency.
    if !require_strict || (parse_errors == 0 && unresolved_payloads == 0) {
        crate::metadata::cache_extraction_outcome(
            guard,
            outcome,
            Some(summary.clone()),
            payload_versions,
            /*summary_is_strict*/ require_strict,
        )
        .await;
    }

    Ok(summary)
}

/// Read up to `HEAD_RECORD_LIMIT` records from the start of the rollout file at `path`.
/// This should be enough to produce a summary including the session meta line.
pub async fn read_head_for_summary(path: &Path) -> io::Result<Vec<serde_json::Value>> {
    let mut lines = compression::open_rollout_line_reader(path).await?;
    lines.exclude_context_replay();
    let mut head = Vec::new();

    for _ in 0..HEAD_RECORD_LIMIT {
        let Some(line) = lines.next_line().await? else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() || is_inline_context_replay(trimmed) {
            continue;
        }
        if let Ok(rollout_line) = serde_json::from_str::<RolloutLine>(trimmed) {
            match rollout_line.item {
                RolloutItem::SessionMeta(session_meta_line) => {
                    if let Ok(value) = serde_json::to_value(session_meta_line) {
                        head.push(value);
                    }
                }
                RolloutItem::ResponseItem(item) => {
                    if let Ok(value) = serde_json::to_value(item) {
                        head.push(value);
                    }
                }
                RolloutItem::InterAgentCommunication(communication) => {
                    if let Ok(value) = serde_json::to_value(communication.to_model_input_item()) {
                        head.push(value);
                    }
                }
                RolloutItem::InterAgentCommunicationMetadata { .. }
                | RolloutItem::ToolManifest(_)
                | RolloutItem::ContextReplay { .. }
                | RolloutItem::SamplingBoundary(_)
                | RolloutItem::ReasoningGeneration(_)
                | RolloutItem::SessionDiagnostics(_)
                | RolloutItem::Compacted(_)
                | RolloutItem::TurnContext(_)
                | RolloutItem::WorldState(_)
                | RolloutItem::AdditionalContextState { .. }
                | RolloutItem::EventMsg(_) => {}
            }
        }
    }

    Ok(head)
}

fn is_inline_context_replay(line: &str) -> bool {
    matches!(
        crate::metadata::rollout_record_tag(line.as_bytes()),
        Some((b"context_replay", _))
    )
}

fn event_msg_preview(event: &EventMsg) -> Option<String> {
    match event {
        EventMsg::UserMessage(user) => user_message_preview(user),
        EventMsg::ItemCompleted(event) => match &event.item {
            TurnItem::UserMessage(user) => {
                user_message_preview(&user.as_legacy_user_message_event())
            }
            _ => None,
        },
        EventMsg::ThreadGoalUpdated(event) => {
            let objective = event.goal.objective.trim();
            (!objective.is_empty()).then(|| objective.to_string())
        }
        _ => None,
    }
}

/// Read the SessionMetaLine from the head of a rollout file for reuse by
/// callers that need the session metadata (e.g. to derive a cwd for config).
pub async fn read_session_meta_line(path: &Path) -> io::Result<SessionMetaLine> {
    let mut lines = compression::open_rollout_line_reader(path).await?;
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        crate::recorder::reject_unknown_thread_history_mode(&value)?;
        if value.get("type").and_then(serde_json::Value::as_str) == Some("session_meta") {
            return match RolloutLine::from_json_value(value) {
                Ok(RolloutLine {
                    item: RolloutItem::SessionMeta(meta),
                    ..
                }) => Ok(meta),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid canonical session metadata",
                )),
            };
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("rollout at {} has no session metadata", path.display()),
    ))
}

async fn file_modified_time(path: &Path) -> io::Result<Option<OffsetDateTime>> {
    Ok(compression::file_modified_time(path)
        .await?
        .and_then(truncate_to_millis))
}

fn format_rfc3339(dt: OffsetDateTime) -> Option<String> {
    dt.format(&Rfc3339).ok()
}

fn truncate_to_millis(dt: OffsetDateTime) -> Option<OffsetDateTime> {
    let millis_nanos = (dt.nanosecond() / 1_000_000) * 1_000_000;
    dt.replace_nanosecond(millis_nanos).ok()
}

async fn find_thread_path_by_id_str_in_subdir(
    codex_home: &Path,
    subdir: &str,
    id_str: &str,
    state_db_ctx: Option<&codex_state::StateRuntime>,
    lookup: Option<&mut NameRolloutLookup>,
) -> io::Result<Option<(PathBuf, Option<SessionMetaLine>)>> {
    // Validate UUID format early.
    if Uuid::parse_str(id_str).is_err() {
        return Ok(None);
    }

    // Prefer DB lookup, then fall back to rollout file search.
    // TODO(jif): sqlite migration phase 1
    let archived_only = match subdir {
        SESSIONS_SUBDIR => Some(false),
        ARCHIVED_SESSIONS_SUBDIR => Some(true),
        _ => None,
    };
    let thread_id = ThreadId::from_string(id_str).ok();
    let mut fallback_reason = state_db_ctx.is_none().then_some("db_unavailable");
    if let Some(state_db_ctx) = state_db_ctx
        && let Some(thread_id) = thread_id
    {
        match state_db_ctx
            .find_rollout_path_by_id(thread_id, archived_only)
            .await
        {
            Ok(Some(db_path)) => {
                if let Some(existing_db_path) =
                    compression::existing_rollout_path(db_path.as_path()).await
                {
                    match verified_rollout_identity(&existing_db_path).await {
                        Ok((id, header)) if id == thread_id => {
                            return Ok(Some((existing_db_path, header)));
                        }
                        Ok((id, _)) => {
                            tracing::error!(
                                "state db returned rollout path for thread {id_str} but file belongs to thread {}: {}",
                                id,
                                existing_db_path.display()
                            );
                            tracing::warn!(
                                "state db discrepancy during find_thread_path_by_id_str_in_subdir: mismatched_db_path"
                            );
                            codex_state::record_fallback(
                                "find_thread_path",
                                "mismatch",
                                /*telemetry_override*/ None,
                            );
                        }
                        Err(err) => {
                            tracing::debug!(
                                "state db returned rollout path for thread {id_str} that could not be verified: {}: {err}",
                                existing_db_path.display()
                            );
                        }
                    }
                } else {
                    tracing::error!(
                        "state db returned stale rollout path for thread {id_str}: {}",
                        db_path.display()
                    );
                    tracing::warn!(
                        "state db discrepancy during find_thread_path_by_id_str_in_subdir: stale_db_path"
                    );
                    codex_state::record_fallback(
                        "find_thread_path",
                        "stale_path",
                        /*telemetry_override*/ None,
                    );
                }
            }
            Ok(None) => fallback_reason = Some("missing_row"),
            Err(err) => {
                tracing::warn!(
                    "state db find_rollout_path_by_id failed during find_path_query: {err}"
                );
                fallback_reason = Some("db_error");
            }
        }
    }

    let mut root = codex_home.to_path_buf();
    root.push(subdir);
    if !tokio::fs::try_exists(&root).await? {
        return Ok(None);
    }
    let found = find_rollout_location_by_id_from_filenames(root.as_path(), id_str, lookup).await?;
    if let Some((found_path, _)) = found.as_ref() {
        tracing::debug!("state db missing rollout path for thread {id_str}");
        tracing::warn!(
            "state db discrepancy during find_thread_path_by_id_str_in_subdir: falling_back"
        );
        if let Some(reason) = fallback_reason {
            codex_state::record_fallback(
                "find_thread_path",
                reason,
                /*telemetry_override*/ None,
            );
        }
        state_integration::read_repair_rollout_path(
            state_db_ctx,
            thread_id,
            archived_only,
            found_path.as_path(),
        )
        .await;
    }

    Ok(found)
}

// Damaged payloads remain recoverable through the canonical reader, but a
// filename alone (including an empty file) must never establish ownership.
pub async fn verified_rollout_thread_id(path: &Path) -> io::Result<ThreadId> {
    verified_rollout_identity(path).await.map(|(id, _)| id)
}

async fn verified_rollout_identity(path: &Path) -> io::Result<(ThreadId, Option<SessionMetaLine>)> {
    match read_session_meta_line(path).await {
        Ok(meta) => Ok((meta.meta.id, Some(meta))),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            let mut has_valid_item = false;
            let (id, parse_errors) = RolloutRecorder::for_each_rollout_item(path, |_| {
                has_valid_item = true;
            })
            .await?;
            if has_valid_item
                && parse_errors > 0
                && let Some(id) = id
            {
                Ok((id, None))
            } else {
                Err(error)
            }
        }
        Err(error) => Err(error),
    }
}


/// Request-local cache of filenames for the active-collection name resolver.
/// Header checks and DB authority remain per candidate and newest-first.
#[derive(Default)]
pub(crate) enum NameRolloutLookup {
    #[default]
    Unscanned,
    Complete(HashMap<Uuid, Vec<PathBuf>>),
    TooLarge,
    Batch {
        targets: std::collections::HashSet<Uuid>,
        paths: Option<HashMap<Uuid, Vec<PathBuf>>>,
    },
}

async fn find_rollout_location_by_id_from_filenames(
    root: &Path,
    id_str: &str,
    mut lookup: Option<&mut NameRolloutLookup>,
) -> io::Result<Option<(PathBuf, Option<SessionMetaLine>)>> {
    let Ok(target) = Uuid::parse_str(id_str) else {
        return Ok(None);
    };
    if let Some(NameRolloutLookup::Complete(paths) | NameRolloutLookup::Batch { paths: Some(paths), .. }) =
        lookup.as_deref_mut()
    {
        let mut found = None;
        for path in paths.remove(&target).unwrap_or_default() {
            consider_rollout_location(path, target, &mut found).await;
        }
        return Ok(found);
    }
    const MAX_NAME_LOOKUP_PATHS: usize = 16_384;
    let targets = match lookup.as_deref() {
        Some(NameRolloutLookup::Batch { targets, .. }) => Some(targets),
        _ => None,
    };
    let mut names = (targets.is_some() || matches!(lookup.as_deref(), Some(NameRolloutLookup::Unscanned)))
        .then(HashMap::<Uuid, Vec<PathBuf>>::new);
    let mut retained = 0;
    let mut stack = vec![root.to_path_buf()];
    let mut found: Option<(PathBuf, Option<SessionMetaLine>)> = None;
    while let Some(dir) = stack.pop() {
        let mut read_dir = match tokio::fs::read_dir(dir.as_path()).await {
            Ok(read_dir) => read_dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        while let Some(entry) = read_dir.next_entry().await? {
            let path = entry.path();
            let file_type = entry.file_type().await?;
            if file_type.is_dir() {
                stack.push(path);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let Some(rollout_file) = compression::RolloutFile::from_path_async(path).await else {
                continue;
            };
            let Some(id) = rollout_filename_uuid(rollout_file.plain_file_name()) else {
                continue;
            };
            let path = rollout_file.into_path();
            if let Some(names) = names.as_mut()
                && targets.is_none_or(|targets| targets.contains(&id))
            {
                names.entry(id).or_default().push(path.clone());
                retained += 1;
                if retained >= MAX_NAME_LOOKUP_PATHS {
                    // A partial inventory cannot prove absence, even if there
                    // are pathological numbers of paths for a single ID.
                    names.clear();
                }
            }
            if retained >= MAX_NAME_LOOKUP_PATHS {
                names = None;
            }
            if id == target {
                consider_rollout_location(path, target, &mut found).await;
            }
        }
    }
    if let Some(lookup) = lookup {
        if let Some(names) = names.as_mut() {
            names.remove(&target);
        }
        match lookup {
            NameRolloutLookup::Unscanned => {
                *lookup = names.map_or(NameRolloutLookup::TooLarge, NameRolloutLookup::Complete);
            }
            NameRolloutLookup::Batch { paths, .. } => *paths = names,
            _ => {}
        }
    }
    Ok(found)
}

async fn consider_rollout_location(
    candidate: PathBuf,
    target: Uuid,
    found: &mut Option<(PathBuf, Option<SessionMetaLine>)>,
) {
    let Some(path) = compression::existing_rollout_path(&candidate).await else {
        return;
    };
    if let Ok((id, header)) = verified_rollout_identity(&path).await
        && id.to_string() == target.to_string()
        && found.as_ref().is_none_or(|(current, _)| path < *current)
    {
        *found = Some((path, header));
    }
}

// Keep bulk absence checks equivalent to the single-ID lookup, including
// alternate UUID spellings and legacy timestamp/prefix forms.
fn rollout_filename_uuid(name: &str) -> Option<Uuid> {
    let stem = name.strip_suffix(".jsonl")?;
    parse_timestamp_uuid_from_filename(name)
        .map(|(_, id)| id)
        .or_else(|| stem.char_indices()
            .filter(|(_, c)| *c == '-')
            .find_map(|(i, _)| Uuid::parse_str(&stem[i + 1..]).ok()))
}

/// One bounded directory inventory for a set of thread IDs. Header validation
/// remains per-ID so callers can preserve their existing database/error order.
#[derive(Debug)]
pub struct ThreadRolloutInventory {
    paths: HashMap<ThreadId, Vec<PathBuf>>,
    enumeration_error: Option<std::sync::Arc<io::Error>>,
}

impl ThreadRolloutInventory {
    pub async fn scan(home: &Path, thread_ids: &[ThreadId]) -> Self {
        let mut visited = 0;
        Self::scan_roots(
            vec![home.join(SESSIONS_SUBDIR), home.join(ARCHIVED_SESSIONS_SUBDIR)],
            thread_ids,
            &mut visited,
        )
        .await
    }

    async fn scan_roots(
        mut stack: Vec<PathBuf>,
        thread_ids: &[ThreadId],
        visited: &mut usize,
    ) -> Self {
        let observed = tracing::enabled!(target: "codex_storage_runtime", tracing::Level::TRACE)
            .then(std::time::Instant::now);
        let requested: HashMap<_, _> = thread_ids.iter().copied()
            .filter_map(|id| Uuid::parse_str(&id.to_string()).ok().map(|uuid| (uuid, id)))
            .collect();
        let mut inventory = Self { paths: HashMap::new(), enumeration_error: None };
        if requested.is_empty() { return inventory; }
        let result = async {
            while let Some(directory) = stack.pop() {
                let mut entries = match tokio::fs::read_dir(directory).await {
                    Ok(entries) => entries,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                while let Some(entry) = entries.next_entry().await? {
                    *visited += 1;
                    if *visited > 1_000_000 {
                        return Err(io::Error::other(
                            "rollout enumeration limit exceeded; no mutation performed",
                        ));
                    }
                    let kind = entry.file_type().await?;
                    if kind.is_dir() {
                        stack.push(entry.path());
                        continue;
                    }
                    if !kind.is_file() { continue; }
                    let Some(file) = compression::RolloutFile::from_path_async(entry.path()).await
                    else {
                        continue;
                    };
                    let id = rollout_filename_uuid(file.plain_file_name())
                        .and_then(|uuid| requested.get(&uuid).copied());
                    if let Some(id) = id {
                        inventory.paths.entry(id).or_default().push(file.into_path());
                    }
                }
            }
            Ok::<_, io::Error>(())
        }.await;
        // An earlier matching header error must still precede a later scan
        // error. Keep the traversed prefix and report the latter after those
        // headers, exactly where a first per-ID traversal would encounter it.
        inventory.enumeration_error = result.err().map(std::sync::Arc::new);
        if let Some(started) = observed {
            tracing::trace!(target: "codex_storage_runtime", stage = "rollout_inventory",
                elapsed_us = started.elapsed().as_micros() as u64, visited_entries = *visited,
                requested_ids = requested.len(), matched_ids = inventory.paths.len(),
                complete = inventory.enumeration_error.is_none());
        }
        inventory
    }

    /// Whether the inventory can establish absence, rather than only presence.
    pub fn is_complete(&self) -> bool {
        self.enumeration_error.is_none()
    }

    /// Consume one requested ID in the caller's original first-seen order.
    pub async fn take_paths(&mut self, thread_id: ThreadId) -> io::Result<Vec<PathBuf>> {
        let mut paths = Vec::new();
        for path in self.paths.remove(&thread_id).unwrap_or_default() {
            if read_session_meta_line(&path).await?.meta.id == thread_id {
                paths.push(path);
            }
        }
        if let Some(error) = &self.enumeration_error {
            return Err(io::Error::new(error.kind(), std::sync::Arc::clone(error)));
        }
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

/// Listing is active-first and can skip individual invalid copies. Mutations
/// continue to use the strict inventory and its original error ordering.
pub(crate) async fn find_listed_rollout_relocations(
    home: &Path,
    thread_ids: &[ThreadId],
) -> HashMap<ThreadId, (PathBuf, bool)> {
    let mut visited = 0;
    let mut active = ThreadRolloutInventory::scan_roots(
        vec![home.join(SESSIONS_SUBDIR)],
        thread_ids,
        &mut visited,
    )
    .await;
    if !active.is_complete() {
        return HashMap::new();
    }
    let mut located = HashMap::new();
    let mut remaining = Vec::new();
    for &id in thread_ids {
        if let Some(path) = take_listed_rollout_path(&mut active, id).await {
            located.insert(id, (path, false));
        } else {
            remaining.push(id);
        }
    }
    if !remaining.is_empty() {
        let mut archived = ThreadRolloutInventory::scan_roots(
            vec![home.join(ARCHIVED_SESSIONS_SUBDIR)],
            &remaining,
            &mut visited,
        )
        .await;
        if archived.is_complete() {
            for id in remaining {
                if let Some(path) = take_listed_rollout_path(&mut archived, id).await {
                    located.insert(id, (path, true));
                }
            }
        }
    }
    located
}

async fn take_listed_rollout_path(
    inventory: &mut ThreadRolloutInventory,
    id: ThreadId,
) -> Option<PathBuf> {
    let mut best: Option<PathBuf> = None;
    for candidate in inventory.paths.remove(&id).unwrap_or_default() {
        let Some(path) = compression::existing_rollout_path(&candidate).await else {
            continue;
        };
        if best.as_ref().is_none_or(|current| path < *current)
            && verified_rollout_thread_id(&path)
                .await
                .is_ok_and(|thread_id| thread_id == id)
        {
            best = Some(path);
        }
    }
    best
}

/// Locate every physical rollout copy for one thread, retaining header checks.
pub async fn find_thread_rollout_paths(
    home: &Path,
    thread_id: ThreadId,
) -> io::Result<Vec<PathBuf>> {
    let mut inventory = ThreadRolloutInventory::scan(home, &[thread_id]).await;
    inventory.take_paths(thread_id).await
}

pub async fn find_thread_path_by_id_str(
    codex_home: &Path,
    id_str: &str,
    state_db_ctx: Option<&codex_state::StateRuntime>,
) -> io::Result<Option<PathBuf>> {
    find_thread_path_by_id_str_in_subdir(codex_home, SESSIONS_SUBDIR, id_str, state_db_ctx, None)
        .await.map(|found| found.map(|(path, _)| path))
}

pub(crate) async fn find_thread_path_and_meta_by_id_str(
    codex_home: &Path,
    id_str: &str,
    state_db_ctx: Option<&codex_state::StateRuntime>,
    lookup: &mut NameRolloutLookup,
) -> io::Result<Option<(PathBuf, Option<SessionMetaLine>)>> {
    find_thread_path_by_id_str_in_subdir(codex_home, SESSIONS_SUBDIR, id_str, state_db_ctx, Some(lookup)).await
}

/// Locate an archived thread rollout file by its UUID string.
pub async fn find_archived_thread_path_by_id_str(
    codex_home: &Path,
    id_str: &str,
    state_db_ctx: Option<&codex_state::StateRuntime>,
) -> io::Result<Option<PathBuf>> {
    find_thread_path_by_id_str_in_subdir(codex_home, ARCHIVED_SESSIONS_SUBDIR, id_str, state_db_ctx, None)
        .await.map(|found| found.map(|(path, _)| path))
}

/// Extract the `YYYY/MM/DD` directory components from a rollout filename.
pub fn rollout_date_parts(file_name: &OsStr) -> Option<(String, String, String)> {
    let name = file_name.to_string_lossy();
    let date = name.strip_prefix("rollout-")?.get(..10)?;
    let year = date.get(..4)?.to_string();
    let month = date.get(5..7)?.to_string();
    let day = date.get(8..10)?.to_string();
    Some((year, month, day))
}

