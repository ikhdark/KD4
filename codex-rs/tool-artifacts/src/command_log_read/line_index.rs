//! Generation-bound command-log line checkpoints and cancellable positioning.
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use tokio_util::sync::CancellationToken;

#[derive(Clone, Eq, PartialEq)]
pub(super) struct CommandLogIdentity {
    path: PathBuf,
    volume: u64,
    file_id: [u8; 16],
    created: i64,
    changed: i64,
    pub(super) bytes: u64,
}

#[derive(Clone, Default)]
pub(super) struct CommandLogLineIndex {
    // Exact byte boundaries only. A boundary at EOF need not start a line.
    points: Vec<(usize, u64)>,
    // Distributed prefix checkpoints cannot be displaced by deep page cursors.
    scan_points: Vec<(usize, u64)>,
}

const COMMAND_LOG_INDEX_POINTS: usize = 1024;
const COMMAND_LOG_INDEX_CACHE_BYTES: usize = 2 * 1024 * 1024;
const COMMAND_LOG_INDEX_CACHE_ENTRIES: usize = 32;

impl CommandLogLineIndex {
    pub(super) fn before(&self, line: usize) -> (usize, u64) {
        [&self.points, &self.scan_points].into_iter().filter_map(|points| {
            let end = points.partition_point(|(known, _)| *known <= line);
            end.checked_sub(1).map(|index| points[index])
        }).max_by_key(|(line, _)| *line).unwrap_or((1, 0))
    }

    pub(super) fn record(&mut self, line: usize, offset: u64) {
        record_line_point(&mut self.points, line, offset);
    }
}

fn record_line_point(points: &mut Vec<(usize, u64)>, line: usize, offset: u64) {
    if points.binary_search_by_key(&line, |(line, _)| *line).is_ok() { return; }
    if points.len() == COMMAND_LOG_INDEX_POINTS / 2 { points.remove(0); }
    let index = points.partition_point(|(known, _)| *known < line);
    points.insert(index, (line, offset));
}

/// Store at most one observed line boundary per bucket without reading ahead.
pub(super) struct LineCheckpointStride {
    bytes: u64,
    next: u64,
}

impl LineCheckpointStride {
    pub(super) fn new(length: u64) -> Self {
        let bytes = length.div_ceil((COMMAND_LOG_INDEX_POINTS / 2) as u64).max(1);
        Self { bytes, next: bytes }
    }

    pub(super) fn resume(&mut self, offset: u64) {
        self.next = (offset / self.bytes).saturating_add(1).saturating_mul(self.bytes);
    }

    pub(super) fn record(&mut self, line: usize, offset: u64, index: &mut CommandLogLineIndex) {
        if offset >= self.next {
            record_line_point(&mut index.scan_points, line, offset);
            self.resume(offset);
        }
    }
}

struct CachedCommandLogIndex {
    identity: CommandLogIdentity,
    index: CommandLogLineIndex,
    bytes: usize,
}

static COMMAND_LOG_INDEXES: std::sync::LazyLock<std::sync::Mutex<std::collections::VecDeque<CachedCommandLogIndex>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::VecDeque::new()));

pub(super) fn lookup_command_log_index(identity: &CommandLogIdentity) -> CommandLogLineIndex {
    COMMAND_LOG_INDEXES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter().find(|entry| &entry.identity == identity)
        .map_or_else(CommandLogLineIndex::default, |entry| entry.index.clone())
}

pub(super) fn retain_command_log_index(identity: CommandLogIdentity, mut index: CommandLogLineIndex) {
    let mut cache = COMMAND_LOG_INDEXES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(position) = cache.iter().position(|entry| entry.identity == identity)
        && let Some(previous) = cache.remove(position)
    {
        for (line, offset) in previous.index.points { index.record(line, offset); }
        for (line, offset) in previous.index.scan_points {
            record_line_point(&mut index.scan_points, line, offset);
        }
    }
    let bytes = std::mem::size_of::<CachedCommandLogIndex>()
        .saturating_add(identity.path.capacity().saturating_mul(2))
        .saturating_add(index.points.capacity().saturating_add(index.scan_points.capacity())
            .saturating_mul(std::mem::size_of::<(usize, u64)>()));
    if bytes > COMMAND_LOG_INDEX_CACHE_BYTES { return; }
    while cache.len() >= COMMAND_LOG_INDEX_CACHE_ENTRIES
        || cache.iter().map(|entry| entry.bytes).sum::<usize>().saturating_add(bytes) > COMMAND_LOG_INDEX_CACHE_BYTES
    { cache.pop_front(); }
    cache.push_back(CachedCommandLogIndex { identity, index, bytes });
}

// A cache hit requires an actual file identity and its change generation, not
// path/mtime or the unauthenticated status digest. Deny writes only during this
// read; retain no file handles in the cache and do not block rename/cleanup.

pub(super) fn command_log_identity(
    file: &File, path: &Path, bytes: u64,
) -> Option<CommandLogIdentity> {
    use std::mem::MaybeUninit;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FILE_ID_INFO, FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx,
    };

    let mut id = MaybeUninit::<FILE_ID_INFO>::zeroed();
    let mut basic = MaybeUninit::<FILE_BASIC_INFO>::zeroed();
    // SAFETY: the live pinned file owns this handle; both aligned buffers and
    // exact sizes match their query classes. Failed queries are never consumed.
    let identified = unsafe {
        GetFileInformationByHandleEx(file.as_raw_handle(), FileIdInfo, id.as_mut_ptr().cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32) != 0
            && GetFileInformationByHandleEx(file.as_raw_handle(), FileBasicInfo, basic.as_mut_ptr().cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32) != 0
    };
    if !identified {
        return None;
    }
    // SAFETY: both successful queries initialized these complete buffers.
    let (id, basic) = unsafe { (id.assume_init(), basic.assume_init()) };
    (basic.CreationTime > 0 && basic.ChangeTime > 0
        && (id.VolumeSerialNumber != 0 || id.FileId.Identifier.iter().any(|byte| *byte != 0)))
        .then(|| CommandLogIdentity {
            path: path.to_owned(), volume: id.VolumeSerialNumber, file_id: id.FileId.Identifier,
            created: basic.CreationTime, changed: basic.ChangeTime, bytes,
        })
}

pub(super) fn check_read_cancellation(cancellation: Option<&CancellationToken>) -> std::io::Result<()> {
    if cancellation.is_some_and(CancellationToken::is_cancelled) {
        return Err(std::io::Error::other("command log recovery cancelled"));
    }
    Ok(())
}

pub(super) struct CommandLogReader<'a> {
    file: &'a File,
    cancellation: Option<&'a CancellationToken>,
    pipe: Option<&'a crate::command_log::PipeView>,
    position: u64,
    /// Where the log of a running command ended when this read started.
    end: Option<u64>,
}

impl<'a> CommandLogReader<'a> {
    pub(super) fn new(
        file: &'a File,
        cancellation: Option<&'a CancellationToken>,
        pipe: Option<&'a crate::command_log::PipeView>,
    ) -> Self {
        Self { file, cancellation, pipe, position: 0, end: None }
    }

    pub(super) fn ending_at(mut self, end: Option<u64>) -> Self {
        self.end = end;
        self
    }
}

impl Read for CommandLogReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        check_read_cancellation(self.cancellation)?;
        // An OS read already in progress cannot be interrupted here.
        let count = if self.cancellation.is_some() { buf.len().min(64 * 1024) } else { buf.len() };
        if let Some(pipe) = self.pipe {
            let read = pipe.read_at(self.file, self.position, &mut buf[..count])?;
            self.position += read as u64;
            return Ok(read);
        }
        let count = match self.end {
            Some(end) => end.saturating_sub(self.file.stream_position()?).min(count as u64) as usize,
            None => count,
        };
        self.file.read(&mut buf[..count])
    }
}

impl Seek for CommandLogReader<'_> {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        check_read_cancellation(self.cancellation)?;
        if let Some(pipe) = self.pipe {
            self.position = match from {
                SeekFrom::Start(start) => Some(start),
                SeekFrom::End(delta) => pipe.bytes().checked_add_signed(delta),
                SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            }.ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
            return Ok(self.position);
        }
        self.file.seek(from)
    }
}

pub(super) fn position_command_jsonl_reader<'a>(
    file: &'a File,
    cancellation: Option<&'a CancellationToken>,
    start_row: usize,
    length: u64,
    index: &mut CommandLogLineIndex,
) -> std::io::Result<BufReader<CommandLogReader<'a>>> {
    let (mut row, mut offset) = index.before(start_row);
    let mut stride = LineCheckpointStride::new(length);
    stride.resume(offset);
    let mut reader = BufReader::new(CommandLogReader::new(file, cancellation, None));
    reader.seek(SeekFrom::Start(offset))?;
    while row < start_row {
        check_read_cancellation(cancellation)?;
        let skipped = reader.skip_until(b'\n')?;
        if skipped == 0 {
            break;
        }
        offset += skipped as u64;
        row += 1;
        stride.record(row, offset, index);
    }
    index.record(row, offset);
    Ok(reader)
}
