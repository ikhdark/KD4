//! Owns the cached lookup of the latest recorded thread names.

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::File;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;
use std::path::PathBuf;

use codex_protocol::ThreadId;

use super::SessionIndexEntry;
use super::parse_index_line;
use super::session_index_path;

const READ_CHUNK_SIZE: usize = 8192;

/// A writer of an older build put this in place of the last byte of a row until the
/// row was complete, so a row that still ends with it was never published.
const UNPUBLISHED_ENTRY_BYTE: u8 = 0;

const MAX_CACHED_IDS: usize = 2048;

const MAX_CACHED_NAME_BYTES: usize = 4 * 1024 * 1024;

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

#[derive(Clone, PartialEq)]
struct IndexVersion {
    identity: (u64, u64),
    length: u64,
    modified: std::time::SystemTime,
}

impl IndexVersion {
    pub(super) fn read(file: &File) -> Option<Self> {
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
