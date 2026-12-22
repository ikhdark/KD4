use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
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
use crate::state_integration;
use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::RolloutLine;
use codex_protocol::protocol::SessionMetaLine;
pub use codex_protocol::protocol::SortDirection;
pub use codex_protocol::protocol::ThreadSortKey;

/// Pagination cursor identifying the last item in a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    ts: OffsetDateTime,
    id: Option<ThreadId>,
}

impl Cursor {
    pub fn timestamp(&self) -> OffsetDateTime {
        self.ts
    }

    pub(crate) fn thread_id(&self) -> Option<ThreadId> {
        self.id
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
        match self.id {
            Some(id) => serializer.serialize_str(&format!("{ts_str}|{id}")),
            None => serializer.serialize_str(&ts_str),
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
        Ok(Self { ts, id: anchor.id })
    }
}

/// Pagination cursor token format: an RFC3339 timestamp with an optional thread ID tie-breaker.
pub fn parse_cursor(token: &str) -> Option<Cursor> {
    let (timestamp, id) = match token.rsplit_once('|') {
        Some((timestamp, id)) => (timestamp, Some(ThreadId::from_string(id).ok()?)),
        None => (token, None),
    };

    let ts = OffsetDateTime::parse(timestamp, &Rfc3339).ok()?;
    Some(Cursor { ts, id })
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

async fn find_thread_path_by_id_str_in_subdir(
    codex_home: &Path,
    subdir: &str,
    id_str: &str,
    state_db_ctx: Option<&codex_state::StateRuntime>,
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
    let found = find_rollout_location_by_id_from_filenames(root.as_path(), id_str).await?;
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


async fn find_rollout_location_by_id_from_filenames(
    root: &Path,
    id_str: &str,
) -> io::Result<Option<(PathBuf, Option<SessionMetaLine>)>> {
    let Ok(target) = Uuid::parse_str(id_str) else {
        return Ok(None);
    };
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
            if id == target {
                consider_rollout_location(path, target, &mut found).await;
            }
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
                    // Preserve physical siblings for absence decisions. A plain
                    // file with a different header must not hide a compressed
                    // history, nor may a directory silently mask either file.
                    let name = entry.file_name();
                    if let Some(id) = name.to_str()
                        .and_then(compression::parse_rollout_file_name)
                        .and_then(rollout_filename_uuid)
                        .and_then(|uuid| requested.get(&uuid).copied())
                    {
                        inventory.paths.entry(id).or_default().push(entry.path());
                    }
                    if kind.is_dir() {
                        stack.push(entry.path());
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
            let plain = compression::plain_rollout_path(&path);
            // Compression or materialization can retire the enumerated spelling
            // before we take physical locks. Require a surviving ordinary file
            // and the same owner; disappearance alone never proves absence.
            match tokio::fs::symlink_metadata(&path).await {
                Ok(meta) if meta.is_file() => {}
                Ok(_) => return Err(io::Error::other("non-regular rollout candidate; absence uncertain")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let current = compression::try_existing_rollout_path(&plain)
                        .await?
                        .ok_or(error)?;
                    if !tokio::fs::symlink_metadata(&current).await?.is_file()
                        || read_session_meta_line(&current).await?.meta.id != thread_id
                    {
                        return Err(io::Error::other("rollout ownership changed during inventory"));
                    }
                    paths.push(current);
                    continue;
                }
                Err(error) => return Err(error),
            }
            if path != plain && tokio::fs::try_exists(&plain).await? {
                // As in normal discovery, the plain copy wins. If its header
                // disagrees we cannot establish who owns the hidden sibling.
                if read_session_meta_line(&plain).await?.meta.id != thread_id {
                    return Err(io::Error::other("ambiguous rollout sibling ownership"));
                }
                paths.push(plain);
            } else if read_session_meta_line(&path).await?.meta.id == thread_id {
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
    find_thread_path_by_id_str_in_subdir(codex_home, SESSIONS_SUBDIR, id_str, state_db_ctx)
        .await.map(|found| found.map(|(path, _)| path))
}

/// Locate an archived thread rollout file by its UUID string.
pub async fn find_archived_thread_path_by_id_str(
    codex_home: &Path,
    id_str: &str,
    state_db_ctx: Option<&codex_state::StateRuntime>,
) -> io::Result<Option<PathBuf>> {
    find_thread_path_by_id_str_in_subdir(codex_home, ARCHIVED_SESSIONS_SUBDIR, id_str, state_db_ctx)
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

