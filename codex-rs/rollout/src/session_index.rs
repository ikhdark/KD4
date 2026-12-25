//! Owns session_index.jsonl, where older builds and a stock Codex record thread names.
//! KD4 only reads it and removes the names of deleted threads; its own names are in the state database.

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
pub use name_lookup::find_thread_names_by_ids;

const SESSION_INDEX_FILE: &str = "session_index.jsonl";
const SESSION_INDEX_LOCK_FILE: &str = "session_index.jsonl.lock";
const SESSION_INDEX_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// One row. The most recent row of a thread has its name.
#[derive(Deserialize)]
struct SessionIndexEntry {
    id: ThreadId,
    thread_name: String,
    #[expect(dead_code, reason = "a row without a time is not an entry")]
    updated_at: String,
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
