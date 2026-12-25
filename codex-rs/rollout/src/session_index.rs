//! Appends to and rewrites session_index.jsonl under its lock.

mod name_lookup;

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
use serde::Deserialize;
use serde::Serialize;
pub use name_lookup::find_thread_names_by_ids;

const SESSION_INDEX_FILE: &str = "session_index.jsonl";
const SESSION_INDEX_LOCK_FILE: &str = "session_index.jsonl.lock";
const UNPUBLISHED_ENTRY_BYTE: u8 = 0;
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
            let temp_file = writer.into_inner().map_err(std::io::IntoInnerError::into_error)?;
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

fn session_index_path(codex_home: &Path) -> PathBuf {
    codex_home.join(SESSION_INDEX_FILE)
}

fn parse_index_line(line: &[u8]) -> Option<SessionIndexEntry> {
    serde_json::from_str(std::str::from_utf8(line).ok()?.trim()).ok()
}
