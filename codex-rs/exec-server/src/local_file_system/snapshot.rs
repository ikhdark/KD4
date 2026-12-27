//! Acquire byte ranges and checksums against a stable file revision.
use std::path::Path;
use tokio::io;
use tokio_util::sync::CancellationToken;

use super::NativeFileIdentity;
use super::check_file_system_cancelled;
use super::native_file_identity;
use crate::FILE_READ_CHUNK_SIZE;
use crate::regular_file;

const REVISION_CHANGED_BETWEEN_PAGES: &str = "file revision changed between byte-range pages; discard the old continuation and start a new read";
/// Waiting tools match this text to tell a busy file from a failed read.
pub const FILE_CHANGED_DURING_RANGE_READ: &str = "file changed during byte-range acquisition";

/// No persistent handles or retained file bytes: each page reopens under its
/// caller's policy, compares the revision, and reads only the bounded range.
/// Default sharing never blocks other processes' writers or deleters, so a
/// page counts only when two reads agree and the handle revision is unchanged:
/// NTFS write/change times have clock-tick granularity, and a same-tick
/// in-place write leaves size and times unchanged. A later page's reopen
/// refuses a replacement.
pub(super) fn read_file_range_sync(
    path: &Path,
    start: u64,
    len: usize,
    expected: Option<&str>,
    cancel: &CancellationToken,
) -> io::Result<codex_file_system::FileRangeRead> {
    check_file_system_cancelled(cancel)?;
    let (file, metadata) = regular_file::open_sync(path)?;
    let revision = file_range_revision(&file, &metadata)?;
    if expected.is_some_and(|expected| expected != revision) {
        return Err(io::Error::other(
            REVISION_CHANGED_BETWEEN_PAGES,
        ));
    }
    if start > metadata.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "byte range starts past end of file",
        ));
    }
    let read_len = (metadata.len() - start).min(len as u64) as usize;
    let mut bytes = vec![0u8; read_len];
    let mut check = vec![0u8; read_len];
    let read = read_full_at(&file, start, &mut bytes)?;
    // A concurrent truncation can end either read early; that is a change.
    let agreed =
        read == read_len && read_full_at(&file, start, &mut check)? == read_len && bytes == check;
    check_file_system_cancelled(cancel)?;
    if !agreed || revision != file_range_revision(&file, &file.metadata()?)? {
        return Err(io::Error::other(FILE_CHANGED_DURING_RANGE_READ));
    }
    Ok(codex_file_system::FileRangeRead {
        bytes,
        file_bytes: metadata.len(),
        revision,
    })
}

/// Fill `buffer` from `offset`, stopping early only at end of file.
fn read_full_at(file: &std::fs::File, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;

    let mut filled = 0;
    while filled < buffer.len() {
        let read = file.seek_read(&mut buffer[filled..], offset + filled as u64)?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    Ok(filled)
}

/// One open, one pass, no retained bytes. Each chunk is hashed only when two
/// reads agree (as for range pages); the handle revision is compared before
/// and after, then the path is reopened so a replacement or deletion during
/// the pass is refused. `None` reports a change.
pub(super) fn checksum_file_sync(
    path: &Path,
    include_text_diagnostics: bool,
    cancel: &CancellationToken,
) -> io::Result<Option<codex_file_system::FileDigest>> {
    use sha2::Digest as _;
    use std::fmt::Write as _;

    check_file_system_cancelled(cancel)?;
    let (file, metadata) = regular_file::open_sync(path)?;
    let revision = file_range_revision(&file, &metadata)?;
    let mut hasher = sha2::Sha256::new();
    let mut diagnostics = include_text_diagnostics
        .then(codex_file_system::TextDiagnosticsScanner::default);
    let mut consume = |chunk: &[u8]| {
        hasher.update(chunk);
        if let Some(diagnostics) = &mut diagnostics {
            diagnostics.push(chunk);
        }
    };
    // Files spanning more than two read chunks overlap acquisition of later
    // chunks with hashing; smaller files keep the single-thread loop.
    let outcome = if metadata.len() > PIPELINED_CHECKSUM_MIN_BYTES {
        checksum_chunks_pipelined(&file, metadata.len(), cancel, &mut consume)?
    } else {
        ChunkedChecksum::Unavailable
    };
    let file_bytes = match outcome {
        ChunkedChecksum::Complete(file_bytes) => file_bytes,
        ChunkedChecksum::Changed => return Ok(None),
        ChunkedChecksum::Unavailable => {
            let Some(file_bytes) =
                checksum_chunks_sequential(&file, metadata.len(), cancel, &mut consume)?
            else {
                return Ok(None);
            };
            file_bytes
        }
    };
    if file_bytes != metadata.len() || revision != file_range_revision(&file, &file.metadata()?)? {
        return Ok(None);
    }
    match regular_file::open_sync(path) {
        Ok((current, current_metadata)) => {
            if revision != file_range_revision(&current, &current_metadata)? {
                return Ok(None);
            }
        }
        Err(error) if is_changed_file_race_error(error.kind()) => return Ok(None),
        Err(error) => return Err(error),
    }
    let sha256 = hasher
        .finalize()
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        });
    Ok(Some(codex_file_system::FileDigest {
        sha256,
        file_bytes,
        revision,
        text_diagnostics: diagnostics.map(codex_file_system::TextDiagnosticsScanner::finish),
    }))
}

/// Checksums of larger files pipeline chunk acquisition with hashing (measured
/// on 64 MiB: -27%, kd4-io-filesystem-latency-ab); small files gain nothing.
const PIPELINED_CHECKSUM_MIN_BYTES: u64 = 2 * FILE_READ_CHUNK_SIZE as u64;

enum ChunkedChecksum {
    /// Every chunk agreed on both reads and was consumed; total bytes.
    Complete(u64),
    /// Two reads disagreed or the file grew past its opened length.
    Changed,
    /// The pipelined reader could not start; nothing was consumed.
    Unavailable,
}

/// Each chunk is consumed only when two positional reads agree.
fn checksum_chunks_sequential(
    file: &std::fs::File,
    expected_len: u64,
    cancel: &CancellationToken,
    consume: &mut dyn FnMut(&[u8]),
) -> io::Result<Option<u64>> {
    let mut buffer = vec![0u8; FILE_READ_CHUNK_SIZE];
    let mut check = vec![0u8; FILE_READ_CHUNK_SIZE];
    let mut file_bytes = 0u64;
    loop {
        check_file_system_cancelled(cancel)?;
        let read = read_full_at(file, file_bytes, &mut buffer)?;
        if read == 0 {
            return Ok(Some(file_bytes));
        }
        if read_full_at(file, file_bytes, &mut check[..read])? != read
            || buffer[..read] != check[..read]
        {
            return Ok(None);
        }
        file_bytes += read as u64;
        if file_bytes > expected_len {
            return Ok(None);
        }
        consume(&buffer[..read]);
    }
}

/// The sequential contract, with a scoped reader thread acquiring and
/// double-checking the next chunks (at most three buffers) while this thread
/// consumes the current one. Chunks are consumed strictly in file order.
fn checksum_chunks_pipelined(
    file: &std::fs::File,
    expected_len: u64,
    cancel: &CancellationToken,
    consume: &mut dyn FnMut(&[u8]),
) -> io::Result<ChunkedChecksum> {
    use std::sync::mpsc;
    enum Chunk {
        Data(Vec<u8>, usize),
        Changed,
        End,
    }
    std::thread::scope(|scope| {
        let (full_tx, full_rx) = mpsc::sync_channel::<io::Result<Chunk>>(2);
        let (empty_tx, empty_rx) = mpsc::channel::<Vec<u8>>();
        for _ in 0..3 {
            let _ = empty_tx.send(vec![0u8; FILE_READ_CHUNK_SIZE]);
        }
        let reader = std::thread::Builder::new()
            .name("checksum-reader".into())
            .spawn_scoped(scope, move || {
                let mut check = vec![0u8; FILE_READ_CHUNK_SIZE];
                let mut offset = 0u64;
                loop {
                    if let Err(error) = check_file_system_cancelled(cancel) {
                        let _ = full_tx.send(Err(error));
                        return;
                    }
                    let Ok(mut buffer) = empty_rx.recv() else {
                        return;
                    };
                    let chunk = (|| {
                        let read = read_full_at(file, offset, &mut buffer)?;
                        if read == 0 {
                            return Ok(Chunk::End);
                        }
                        if read_full_at(file, offset, &mut check[..read])? != read
                            || buffer[..read] != check[..read]
                        {
                            return Ok(Chunk::Changed);
                        }
                        offset += read as u64;
                        Ok(Chunk::Data(std::mem::take(&mut buffer), read))
                    })();
                    let last = !matches!(chunk, Ok(Chunk::Data(..)));
                    if full_tx.send(chunk).is_err() || last {
                        return;
                    }
                }
            });
        if reader.is_err() {
            return Ok(ChunkedChecksum::Unavailable);
        }
        let mut file_bytes = 0u64;
        let outcome = loop {
            if let Err(error) = check_file_system_cancelled(cancel) {
                break Err(error);
            }
            match full_rx.recv() {
                Ok(Ok(Chunk::Data(buffer, read))) => {
                    file_bytes += read as u64;
                    if file_bytes > expected_len {
                        break Ok(ChunkedChecksum::Changed);
                    }
                    consume(&buffer[..read]);
                    let _ = empty_tx.send(buffer);
                }
                Ok(Ok(Chunk::End)) => break Ok(ChunkedChecksum::Complete(file_bytes)),
                Ok(Ok(Chunk::Changed)) => break Ok(ChunkedChecksum::Changed),
                Ok(Err(error)) => break Err(error),
                Err(_) => break Err(io::Error::other("checksum reader stopped")),
            }
        };
        // Release the reader before the scope joins it.
        drop(empty_tx);
        drop(full_rx);
        outcome
    })
}

fn file_range_revision(file: &std::fs::File, metadata: &std::fs::Metadata) -> io::Result<String> {
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx,
    };
    let identity = native_file_identity(file)?;
    let mut basic = std::mem::MaybeUninit::<FILE_BASIC_INFO>::uninit();
    // SAFETY: the live file handle and correctly sized output remain valid.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as _,
            FileBasicInfo,
            basic.as_mut_ptr().cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful call initialized the output.
    let basic = unsafe { basic.assume_init() };
    Ok(format!(
        "v2:{:x}:{:032x}:{:x}:{:x}:{:x}:{:x}:{:x}",
        identity.volume_serial_number,
        u128::from_be_bytes(identity.file_id),
        metadata.len(),
        metadata.creation_time(),
        metadata.last_write_time(),
        basic.ChangeTime,
        basic.FileAttributes
    ))
}

struct NativeFileState {
    metadata: std::fs::Metadata,
    identity: NativeFileIdentity,
}

pub(super) fn read_bounded_file_sync(
    open: impl FnMut() -> io::Result<(std::fs::File, std::fs::Metadata)>,
    max_bytes: usize,
    cancel: &CancellationToken,
) -> io::Result<Option<Vec<u8>>> {
    read_bounded_source_sync(open, max_bytes, cancel, ReopenPolicy::Snapshot)
}

#[derive(Clone, Copy)]
pub(super) enum ReopenPolicy { Snapshot, Guarded }

impl ReopenPolicy {
    pub(super) fn handle_error(self, error: io::Error) -> io::Error {
        // Only the initial pathname lookup can establish guarded absence.
        match (self, error.kind()) {
            (Self::Guarded, io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
                io::Error::other(error)
            }
            _ => error,
        }
    }
}

pub(super) fn read_bounded_source_sync(
    mut open: impl FnMut() -> io::Result<(std::fs::File, std::fs::Metadata)>,
    max_bytes: usize,
    cancel: &CancellationToken,
    policy: ReopenPolicy,
) -> io::Result<Option<Vec<u8>>> {
    check_file_system_cancelled(cancel)?;
    let (file, metadata) = open()?;
    let expected_len = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
    let capacity = if expected_len <= max_bytes {
        expected_len.min(FILE_READ_CHUNK_SIZE)
    } else {
        0
    };
    let mut bytes = Vec::with_capacity(capacity);
    let Some(first) = read_bounded_file_snapshot(file, metadata, max_bytes, cancel, |chunk| {
        bytes.extend_from_slice(chunk)
    }).map_err(|error| policy.handle_error(error))?
    else {
        return Ok(None);
    };
    // A replacement/disappearance after the first read is a changed snapshot.
    let verification: io::Result<bool> = (|| {
        check_file_system_cancelled(cancel)?;
        let (file, metadata) = open()?;
        let mut offset = 0usize;
        let mut matches = true;
        let Some(second) =
            read_bounded_file_snapshot(file, metadata, max_bytes, cancel, |chunk| {
                let end = offset + chunk.len();
                matches &= bytes.get(offset..end) == Some(chunk);
                offset = end;
                // Do not short-circuit: later I/O errors still take precedence.
            }).map_err(|error| policy.handle_error(error))?
        else {
            return Ok(false);
        };
        check_file_system_cancelled(cancel)?;
        let (file, metadata) = open()?;
        let final_state = NativeFileState {
            identity: native_file_identity(&file).map_err(|error| policy.handle_error(error))?,
            metadata,
        };
        Ok(matches
            && offset == bytes.len()
            && !native_file_metadata_changed(&first.metadata, &second.metadata)
            && first.identity == second.identity
            && !native_file_metadata_changed(&second.metadata, &final_state.metadata)
            && second.identity == final_state.identity)
    })();
    match verification {
        Ok(true) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Ok(false) => Ok(None),
        Err(err) if matches!(policy, ReopenPolicy::Snapshot) && is_changed_file_race_error(err.kind()) => Ok(None),
        Err(err) => Err(err),
    }
}

fn read_bounded_file_snapshot(
    mut file: std::fs::File,
    metadata_before: std::fs::Metadata,
    max_bytes: usize,
    cancel: &CancellationToken,
    consume: impl FnMut(&[u8]),
) -> io::Result<Option<NativeFileState>> {
    let identity_before = native_file_identity(&file)?;
    let expected_len = usize::try_from(metadata_before.len()).unwrap_or(usize::MAX);
    if expected_len > max_bytes {
        return Ok(None);
    }

    let Some(bytes_read) =
        read_bounded_chunks(&mut file, expected_len, max_bytes, cancel, consume)?
    else {
        return Ok(None);
    };

    let metadata_after = file.metadata()?;
    let identity_after = native_file_identity(&file)?;
    if bytes_read != expected_len
        || native_file_metadata_changed(&metadata_before, &metadata_after)
        || identity_before != identity_after
    {
        return Ok(None);
    }
    Ok(Some(NativeFileState {
        metadata: metadata_before,
        identity: identity_before,
    }))
}

fn read_bounded_chunks(
    reader: &mut impl std::io::Read,
    expected_len: usize,
    max_bytes: usize,
    cancel: &CancellationToken,
    mut consume: impl FnMut(&[u8]),
) -> io::Result<Option<usize>> {
    // Small files should not allocate a full transfer block. Grow if the file
    // grows, but never retain a second file-sized buffer.
    let capacity = expected_len
        .saturating_add(1)
        .clamp(32, FILE_READ_CHUNK_SIZE)
        .min(max_bytes.saturating_add(1));
    let mut scratch = vec![0u8; capacity];
    let mut total = 0usize;
    loop {
        check_file_system_cancelled(cancel)?;
        let len = scratch
            .len()
            .min(max_bytes.saturating_sub(total).saturating_add(1));
        let read = match reader.read(&mut scratch[..len]) {
            Ok(0) => return Ok(Some(total)),
            Ok(read) => read,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if read > max_bytes.saturating_sub(total) {
            return Ok(None);
        }
        consume(&scratch[..read]);
        total += read;
        if read == scratch.len() && scratch.len() < FILE_READ_CHUNK_SIZE && total < max_bytes {
            scratch.resize((scratch.len() * 2).min(FILE_READ_CHUNK_SIZE), 0);
        }
    }
}

fn native_file_metadata_changed(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    before.len() != after.len()
        || before.modified().ok() != after.modified().ok()
        || before.created().ok() != after.created().ok()
        || before.is_file() != after.is_file()
        || before.is_dir() != after.is_dir()
        || before.is_symlink() != after.is_symlink()
        || platform_file_metadata_changed(before, after)
}

fn platform_file_metadata_changed(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    before.file_attributes() != after.file_attributes()
        || before.creation_time() != after.creation_time()
        || before.last_write_time() != after.last_write_time()
}

fn is_changed_file_race_error(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidInput
    )
}
