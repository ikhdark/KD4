use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::File;
use std::io::BufRead;
use std::io::BufReader;
use std::io::BufWriter;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use codex_protocol::ThreadId;
use codex_protocol::protocol::SessionMetaLine;
use serde::Deserialize;
use serde::Serialize;

const SESSION_INDEX_FILE: &str = "session_index.jsonl";
const SESSION_INDEX_LOCK_FILE: &str = "session_index.jsonl.lock";
const UNPUBLISHED_ENTRY_BYTE: u8 = 0;
const READ_CHUNK_SIZE: usize = 8192;
const MAX_CACHED_IDS: usize = 2048;
const MAX_CACHED_NAME_BYTES: usize = 4 * 1024 * 1024;
const SESSION_INDEX_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionIndexEntry {
    pub id: ThreadId,
    pub thread_name: String,
    pub updated_at: String,
}

/// Append a thread name update to the session index.
/// Name updates are append-only; the most recent entry wins when resolving names or ids.
pub async fn append_thread_name(
    codex_home: &Path,
    thread_id: ThreadId,
    name: &str,
) -> std::io::Result<()> {
    use time::OffsetDateTime;
    use time::format_description::well_known::Rfc3339;

    let updated_at = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "unknown".to_string());
    let entry = SessionIndexEntry {
        id: thread_id,
        thread_name: name.to_string(),
        updated_at,
    };
    append_session_index_entry(codex_home, &entry).await
}

/// Append a raw session index entry to `session_index.jsonl`.
/// Consumers scan from the end to find the newest match.
pub async fn append_session_index_entry(
    codex_home: &Path,
    entry: &SessionIndexEntry,
) -> std::io::Result<()> {
    let codex_home = codex_home.to_path_buf();
    let entry = entry.clone();
    tokio::task::spawn_blocking(move || append_session_index_entry_blocking(&codex_home, &entry))
        .await
        .map_err(std::io::Error::other)?
}

fn append_session_index_entry_blocking(
    codex_home: &Path,
    entry: &SessionIndexEntry,
) -> std::io::Result<()> {
    with_session_index_lock(codex_home, || {
        let path = session_index_path(codex_home);
        // The sidecar lock serializes appends and removals. A seekable writer
        // lets the final one-byte overwrite publish the row after its LF exists.
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)?;
        let mut line = serde_json::to_vec(entry).map_err(std::io::Error::other)?;
        let commit_byte = line
            .pop()
            .ok_or_else(|| std::io::Error::other("empty session index entry"))?;
        // Raw NUL is invalid JSON, even for readers that accept legacy rows
        // without LF and even if a later mutation adds the missing separator.
        line.extend_from_slice(&[UNPUBLISHED_ENTRY_BYTE, b'\n']);
        if file.seek(SeekFrom::End(0))? > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut tail = [0];
            file.read_exact(&mut tail)?;
            if tail[0] != b'\n' {
                file.write_all(b"\n")?;
            }
        }
        file.write_all(&line)?;
        file.flush()?;
        file.seek(SeekFrom::Current(-2))?;
        file.write_all(&[commit_byte])
    })
}

fn with_session_index_lock<T>(
    codex_home: &Path,
    operation: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let lock_path = session_index_lock_path(codex_home);
    let lock_file = File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)?;
    // Bound contention: a suspended or wedged holder (this or another process) must
    // not block every later index mutation forever (upstream #57358).
    let deadline = std::time::Instant::now() + SESSION_INDEX_LOCK_TIMEOUT;
    loop {
        if std::time::Instant::now() >= deadline {
            break;
        }
        match lock_file.try_lock() {
            Ok(()) if std::time::Instant::now() < deadline => return operation(),
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50).min(remaining));
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        ErrorKind::TimedOut,
        "timed out waiting for the session index lock; another Codex process may be suspended",
    ))
}

fn remove_thread_name_entries_blocking(
    codex_home: &Path,
    thread_ids: &HashSet<ThreadId>,
) -> std::io::Result<()> {
    with_session_index_lock(codex_home, || {
        let path = session_index_path(codex_home);
        // Bytes, not text: an append torn inside a multi-byte character must be retained like
        // any other malformed line instead of failing this and every later removal.
        let mut reader = match File::open(&path) {
            Ok(file) => BufReader::new(file),
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        let mut replacement: Option<BufWriter<tempfile::NamedTempFile>> = None;
        let mut line_start = 0;
        let mut line = Vec::new();
        loop {
            let bytes_read = reader.read_until(b'\n', &mut line)?;
            if bytes_read == 0 {
                break;
            }
            let line_end = line_start + bytes_read as u64;
            let should_remove =
                parse_index_line(&line).is_some_and(|entry| thread_ids.contains(&entry.id));
            if should_remove {
                if replacement.is_none() {
                    // Copy the retained prefix only if the index needs rewriting.
                    let mut writer =
                        BufWriter::new(tempfile::NamedTempFile::new_in(codex_home)?);
                    reader.seek(SeekFrom::Start(0))?;
                    let copied = std::io::copy(&mut reader.by_ref().take(line_start), &mut writer)?;
                    if copied != line_start {
                        return Err(std::io::Error::from(ErrorKind::UnexpectedEof));
                    }
                    reader.seek(SeekFrom::Start(line_end))?;
                    replacement = Some(writer);
                }
            } else if let Some(writer) = replacement.as_mut() {
                writer.write_all(&line)?;
                if !line.ends_with(b"\n") {
                    writer.write_all(b"\n")?;
                }
            }
            line_start = line_end;
            line.clear();
        }
        if let Some(writer) = replacement {
            let temp_file = writer.into_inner().map_err(|error| error.into_error())?;
            temp_file.as_file().sync_all()?;
            drop(reader);
            temp_file.persist(path).map_err(|error| error.error)?;
        }
        Ok(())
    })
}

fn session_index_lock_path(codex_home: &Path) -> PathBuf {
    codex_home.join(SESSION_INDEX_LOCK_FILE)
}

/// Remove all recorded names for a thread from the session index.
pub async fn remove_thread_name_entries(
    codex_home: &Path,
    thread_id: ThreadId,
) -> std::io::Result<()> {
    remove_threads_name_entries(codex_home, &[thread_id]).await
}

/// Remove all recorded names for a set of threads in one atomic index rewrite.
pub async fn remove_threads_name_entries(
    codex_home: &Path,
    thread_ids: &[ThreadId],
) -> std::io::Result<()> {
    if thread_ids.is_empty() {
        return Ok(());
    }
    let codex_home = codex_home.to_path_buf();
    let thread_ids = thread_ids.iter().copied().collect::<HashSet<_>>();
    tokio::task::spawn_blocking(move || remove_thread_name_entries_blocking(&codex_home, &thread_ids))
        .await
        .map_err(std::io::Error::other)?
}

/// Find the latest thread name for a thread id, if any.
pub async fn find_thread_name_by_id(
    codex_home: &Path,
    thread_id: &ThreadId,
) -> std::io::Result<Option<String>> {
    let path = session_index_path(codex_home);
    let id = *thread_id;
    tokio::task::spawn_blocking(move || {
        let mut names = cached_raw_thread_names(&path, &HashSet::from([id]))?;
        Ok(names.remove(&id))
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Find the latest thread names for a batch of thread ids.
pub async fn find_thread_names_by_ids(
    codex_home: &Path,
    thread_ids: &HashSet<ThreadId>,
) -> std::io::Result<HashMap<ThreadId, String>> {
    if thread_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let path = session_index_path(codex_home);
    let thread_ids = thread_ids.clone();
    tokio::task::spawn_blocking(move || {
        Ok(cached_raw_thread_names(&path, &thread_ids)?
            .into_iter()
            .filter_map(|(id, mut name)| {
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    return None;
                }
                if name.len() != trimmed.len() {
                    name = trimmed.to_owned();
                }
                Some((id, name))
            })
            .collect())
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Locate a recorded thread rollout and read its session metadata by thread name.
/// Returns the newest indexed name with a readable header that canonical metadata permits.
pub async fn find_thread_meta_by_name_str(
    codex_home: &Path,
    name: &str,
    state_db_ctx: Option<&codex_state::StateRuntime>,
) -> std::io::Result<Option<(PathBuf, SessionMetaLine)>> {
    if name.trim().is_empty() {
        return Ok(None);
    }
    let path = session_index_path(codex_home);
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let name = name.to_string();
    let requested_name = name.clone();
    // Stream matching ids newest-first instead of stopping at the first name hit: the newest entry
    // may point at a thread whose rollout was never materialized.
    // A size-one channel keeps newest-first lookup lazy. Run its blocking
    // producer away from Tokio's blocking pool: the consumer may need that
    // same pool for filesystem discovery before it asks for another ID.
    static NAME_SCAN_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let scan_slot = NAME_SCAN_SLOTS.acquire().await.map_err(std::io::Error::other)?;
    let (complete, scan) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("rollout-name-index".to_owned())
        .spawn(move || {
            let _scan_slot = scan_slot;
            let result = match stream_thread_ids_from_end_by_name(&path, &name, tx) {
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                result => result,
            };
            let _ = complete.send(result);
        })?;

    let mut rollout_lookup = super::list::NameRolloutLookup::default();
    let mut pending = std::collections::VecDeque::new();
    loop {
        if pending.is_empty() && matches!(rollout_lookup, super::list::NameRolloutLookup::Batch { .. }) {
            rollout_lookup = super::list::NameRolloutLookup::TooLarge;
        }
        let thread_id = match pending.pop_front() {
            Some(thread_id) => thread_id,
            None => {
                let Some(thread_id) = rx.recv().await else { break };
                if matches!(rollout_lookup, super::list::NameRolloutLookup::TooLarge) {
                    const NAME_LOOKUP_BATCH: usize = 64;
                    while pending.len() + 1 < NAME_LOOKUP_BATCH {
                        let Some(next) = rx.recv().await else { break };
                        pending.push_back(next);
                    }
                    rollout_lookup = super::list::NameRolloutLookup::Batch {
                        targets: std::iter::once(thread_id).chain(pending.iter().copied())
                            .filter_map(|id| uuid::Uuid::parse_str(&id.to_string()).ok())
                            .collect(),
                        paths: None,
                    };
                }
                thread_id
            }
        };
        // The index is a compatibility projection, not an alias registry. A committed
        // rename or clear revokes stale entries even when its index append failed.
        if let Some(state_db) = state_db_ctx
            && let Some(metadata) = state_db.get_thread(thread_id).await.map_err(std::io::Error::other)?
            && (metadata.title_is_explicit || metadata.thread_name().is_some())
            && metadata.thread_name() != Some(requested_name.as_str())
        {
            continue;
        }
        // Keep walking until a matching id resolves to a loadable rollout so an unsaved or partial
        // rename cannot shadow an older persisted session with the same name.
        if let Some((path, header)) = super::list::find_thread_path_and_meta_by_id_str(
            codex_home,
            &thread_id.to_string(),
            state_db_ctx,
            &mut rollout_lookup,
        )
        .await?
        {
            // A successfully verified header is one request-local observation.
            // Keep the legacy retry only for recoverable header-read failures.
            let header = match header {
                Some(header) => Some(header),
                None => super::list::read_session_meta_line(&path).await.ok(),
            };
            if let Some(session_meta) = header {
                drop(rx);
                scan.await.map_err(std::io::Error::other)??;
                return Ok(Some((path, session_meta)));
            }
        }
    }
    scan.await.map_err(std::io::Error::other)??;

    Ok(None)
}

fn session_index_path(codex_home: &Path) -> PathBuf {
    codex_home.join(SESSION_INDEX_FILE)
}

#[derive(Clone, PartialEq)]
struct IndexVersion {
    identity: (u64, u64),
    length: u64,
    modified: std::time::SystemTime,
}

impl IndexVersion {
    fn read(file: &File) -> Option<Self> {
        let metadata = file.metadata().ok()?;
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            (metadata.dev(), metadata.ino())
        };
        #[cfg(windows)]
        let identity = {
            use std::os::windows::io::AsRawHandle;
            let mut info = std::mem::MaybeUninit::uninit();
            // The opened handle remains live across the identity query/cache.
            if unsafe { windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle(
                file.as_raw_handle().cast(), info.as_mut_ptr(),
            ) } == 0 { return None; }
            let info = unsafe { info.assume_init() };
            (u64::from(info.dwVolumeSerialNumber),
                (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow))
        };
        #[cfg(not(any(unix, windows)))]
        let identity = return None;
        Some(Self { identity, length: metadata.len(), modified: metadata.modified().ok()? })
    }
}

type ObservedNames = HashMap<ThreadId, Option<String>>;

struct CachedNames {
    version: IndexVersion,
    // Keep the old file identity allocated even after atomic replacement.
    _file: File,
    names: ObservedNames,
    complete: bool,
}

fn cached_raw_thread_names(
    path: &Path,
    thread_ids: &HashSet<ThreadId>,
) -> std::io::Result<HashMap<ThreadId, String>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<PathBuf, CachedNames>>> =
        std::sync::OnceLock::new();
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(error),
    };
    let Some(version) = IndexVersion::read(&file) else {
        return scan_index_from_end_by_ids(&mut file, thread_ids, false).map(|(names, _)| names);
    };
    let cache = CACHE.get_or_init(Default::default);
    let mut pending = HashSet::new();
    let mut names = HashMap::new();
    let original_version = {
        let cached = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let original = cached.get(path);
        let matching = original.filter(|entry| entry.version == version);
        for &id in thread_ids {
            match matching.and_then(|entry| entry.names.get(&id)) {
                Some(Some(name)) => {
                    names.insert(id, name.clone());
                }
                Some(None) => {}
                None if matching.is_some_and(|entry| entry.complete) => {}
                None => {
                    pending.insert(id);
                }
            }
        }
        original.map(|entry| entry.version.clone())
    };
    if pending.is_empty() {
        return Ok(names);
    }
    // Sample the publication byte before scanning: the final overwrite can
    // leave both length and a coarse mtime unchanged.
    let cacheable_tail = matches!(has_unpublished_tail(&mut file, version.length), Ok(false));
    let cacheable = cacheable_tail && thread_ids.len() <= MAX_CACHED_IDS;
    let (found, complete) = scan_index_from_end_by_ids(&mut file, &pending, cacheable)?;
    names.extend(found);
    if !cacheable
        || names.values().map(String::len).sum::<usize>() > MAX_CACHED_NAME_BYTES
        || IndexVersion::read(&file).as_ref() != Some(&version)
        || File::open(path)
            .ok()
            .and_then(|file| IndexVersion::read(&file))
            .as_ref()
            != Some(&version)
    {
        return Ok(names);
    }

    let mut cached = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = cached.get(path)
        && (entry.version == version && entry.complete
            || entry.version != version && Some(&entry.version) != original_version.as_ref())
    {
        // A complete same-version map needs no merge. A different version
        // installed since this scan started must not be displaced by this fill.
        return Ok(names);
    }
    if cached.len() >= 4
        && !cached.contains_key(path)
        && let Some(oldest) = cached.keys().next().cloned()
    {
        cached.remove(&oldest);
    }
    // Only the same verified file version may reuse positive or negative names.
    let is_complete = complete.is_some();
    let observed = complete.unwrap_or_else(|| {
        let mut observed = cached
            .remove(path)
            .filter(|entry| entry.version == version)
            .map(|entry| entry.names)
            .unwrap_or_default();
        observed.extend(thread_ids.iter().map(|id| (*id, names.get(id).cloned())));
        if observed.len() > MAX_CACHED_IDS
            || observed.values().filter_map(Option::as_ref).map(String::len).sum::<usize>()
                > MAX_CACHED_NAME_BYTES
        {
            observed = thread_ids.iter().map(|id| (*id, names.get(id).cloned())).collect();
        }
        observed
    });
    cached.insert(
        path.to_path_buf(),
        CachedNames {
            version,
            _file: file,
            names: observed,
            complete: is_complete,
        },
    );
    Ok(names)
}

fn has_unpublished_tail(file: &mut File, length: u64) -> std::io::Result<bool> {
    if length < 2 {
        return Ok(false);
    }
    let mut tail = [0; 2];
    file.seek(SeekFrom::Start(length - 2))?;
    file.read_exact(&mut tail)?;
    Ok(tail == [UNPUBLISHED_ENTRY_BYTE, b'\n'])
}

fn scan_index_from_end_by_ids(
    file: &mut File,
    thread_ids: &HashSet<ThreadId>,
    cacheable: bool,
) -> std::io::Result<(HashMap<ThreadId, String>, Option<ObservedNames>)> {
    let mut pending = thread_ids.clone();
    let mut names = HashMap::with_capacity(thread_ids.len());
    // An otherwise exhaustive scan can prove absences for future lookups of
    // previously unseen IDs without increasing the cache's memory limits.
    let mut complete = cacheable.then(ObservedNames::new);
    let mut name_bytes = 0;
    let exhausted = match scan_index_from_end_for_each_file(file, |entry| {
        let requested = pending.remove(&entry.id);
        if requested && pending.is_empty() {
            names.insert(entry.id, entry.thread_name);
            return false;
        }
        if let Some(all) = complete.as_mut()
            && !all.contains_key(&entry.id)
        {
            name_bytes += entry.thread_name.len();
            if all.len() < MAX_CACHED_IDS && name_bytes <= MAX_CACHED_NAME_BYTES {
                if requested {
                    names.insert(entry.id, entry.thread_name.clone());
                }
                all.insert(entry.id, Some(entry.thread_name));
                return true;
            }
            complete = None;
        }
        if requested {
            names.insert(entry.id, entry.thread_name);
        }
        true
    }) {
        Ok(exhausted) => exhausted,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok((HashMap::new(), None)),
        Err(error) => return Err(error),
    };
    Ok((names, complete.filter(|_| exhausted)))
}

fn stream_thread_ids_from_end_by_name(
    path: &Path,
    name: &str,
    tx: tokio::sync::mpsc::Sender<ThreadId>,
) -> std::io::Result<()> {
    let mut seen = HashSet::new();
    let mut file = File::open(path)?;
    scan_index_from_end_for_each_file(&mut file, |entry| {
        if tx.is_closed() {
            return false;
        }
        // The first row seen for an id is its latest name. Ignore older rows for that id so a
        // historical name cannot be treated as the current one after the thread is renamed.
        !seen.insert(entry.id) || entry.thread_name != name || tx.blocking_send(entry.id).is_ok()
    })?;
    Ok(())
}

/// Return true if the scan reached the start of the file, not if the visitor stopped it.
fn scan_index_from_end_for_each_file(
    file: &mut File,
    mut visit_entry: impl FnMut(SessionIndexEntry) -> bool,
) -> std::io::Result<bool> {
    let mut remaining = file.metadata()?.len();
    let mut line_rev: Vec<u8> = Vec::new();
    let mut discard_line = false;
    let mut buf = vec![0u8; READ_CHUNK_SIZE];

    while remaining > 0 {
        let read_size = usize::try_from(remaining.min(READ_CHUNK_SIZE as u64))
            .map_err(std::io::Error::other)?;
        remaining -= read_size as u64;
        file.seek(SeekFrom::Start(remaining))?;
        file.read_exact(&mut buf[..read_size])?;

        for &byte in buf[..read_size].iter().rev() {
            if byte == b'\n' {
                if !discard_line && !visit_reversed_index_line(&mut line_rev, &mut visit_entry) {
                    return Ok(false);
                }
                discard_line = false;
            } else if !discard_line {
                if byte < b' ' && !matches!(byte, b'\t'..=b'\r') {
                    // This includes the raw NUL unpublished-row marker.
                    line_rev.clear();
                    discard_line = true;
                } else if line_rev.is_empty() && byte.is_ascii() {
                    match byte {
                        b' ' | b'\t'..=b'\r' => {}
                        b'}' | b']' => line_rev.push(byte),
                        // A JSON struct must end with an object or sequence
                        // delimiter. Don't buffer the prefix of a torn tail.
                        _ => discard_line = true,
                    }
                } else {
                    line_rev.push(byte);
                }
            }
        }
    }

    Ok(discard_line || visit_reversed_index_line(&mut line_rev, &mut visit_entry))
}

fn visit_reversed_index_line(
    line_rev: &mut Vec<u8>,
    visit_entry: &mut impl FnMut(SessionIndexEntry) -> bool,
) -> bool {
    if line_rev.is_empty() {
        return true;
    }
    line_rev.reverse();
    let entry = parse_index_line(line_rev);
    line_rev.clear();
    entry.is_none_or(visit_entry)
}

fn parse_index_line(line: &[u8]) -> Option<SessionIndexEntry> {
    serde_json::from_str(std::str::from_utf8(line).ok()?.trim()).ok()
}

