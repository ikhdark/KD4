use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::Metadata;
use std::io;
use std::mem;
use std::path::{Path, PathBuf};

use crate::rt;

const READ_DIR_BATCH_SIZE: usize = 32;

/// An asynchronous directory iterator. Dropping a pending `next()` future does not
/// discard its entries; a later call can resume the scan.
pub struct ReadDir {
    state: ReadDirState,
    buffered: VecDeque<io::Result<DirEntry>>,
}

#[expect(clippy::large_enum_variant, reason = "Keep the directory handle inline when cycling between batches without per-batch allocation")]
enum ReadDirState {
    Ready(std::fs::ReadDir, usize),
    Reading(rt::JoinHandle<ReadDirBatch>),
    Done,
}

struct ReadDirBatch {
    remainder: Option<std::fs::ReadDir>,
    entries: VecDeque<io::Result<DirEntry>>,
}

pub struct DirEntry {
    pub path: PathBuf,
    pub file_name: OsString,
    pub metadata: Metadata,
}

impl DirEntry {
    fn from_std(entry: std::fs::DirEntry) -> io::Result<Self> {
        Ok(Self {
            path: entry.path(),
            file_name: entry.file_name(),
            metadata: entry.metadata()?,
        })
    }
}

// Filesystem operations can block, so these wrappers use the selected runtime's
// blocking thread pool.
pub async fn read<P: AsRef<Path>>(path: P) -> io::Result<Vec<u8>> {
    let path = PathBuf::from(path.as_ref());
    rt::spawn_blocking(move || std::fs::read(path)).await
}

pub async fn read_to_string<P: AsRef<Path>>(path: P) -> io::Result<String> {
    let path = PathBuf::from(path.as_ref());
    rt::spawn_blocking(move || std::fs::read_to_string(path)).await
}

pub async fn create_dir_all<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = PathBuf::from(path.as_ref());
    rt::spawn_blocking(move || std::fs::create_dir_all(path)).await
}

pub async fn remove_file<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = PathBuf::from(path.as_ref());
    rt::spawn_blocking(move || std::fs::remove_file(path)).await
}

pub async fn remove_dir<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = PathBuf::from(path.as_ref());
    rt::spawn_blocking(move || std::fs::remove_dir(path)).await
}

pub async fn remove_dir_all<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = PathBuf::from(path.as_ref());
    rt::spawn_blocking(move || std::fs::remove_dir_all(path)).await
}

pub async fn read_dir(path: PathBuf) -> io::Result<ReadDir> {
    let read_dir = rt::spawn_blocking(move || std::fs::read_dir(path)).await?;

    Ok(ReadDir {
        // Keep time to the first entry independent of the eventual batch size.
        state: ReadDirState::Ready(read_dir, 1),
        buffered: VecDeque::new(),
    })
}

fn read_batch(
    mut read_dir: std::fs::ReadDir,
    mut entries: VecDeque<io::Result<DirEntry>>,
    limit: usize,
    mut read_entry: impl FnMut(std::fs::DirEntry) -> io::Result<DirEntry>,
) -> ReadDirBatch {
    for _ in 0..limit {
        let Some(entry) = read_dir.next() else {
            return ReadDirBatch {
                remainder: None,
                entries,
            };
        };

        let entry = entry.and_then(&mut read_entry);
        let failed = entry.is_err();
        entries.push_back(entry);
        // Preserve error ordering and do not read more until the caller retries.
        if failed {
            break;
        }
    }

    ReadDirBatch {
        remainder: Some(read_dir),
        entries,
    }
}

impl ReadDir {
    /// Read the next entry and its metadata. An error is not an end-of-directory
    /// marker; call again to continue if the underlying iterator can advance.
    pub async fn next(&mut self) -> io::Result<Option<DirEntry>> {
        loop {
            if let Some(entry) = self.buffered.pop_front() {
                return entry.map(Some);
            }

            match &mut self.state {
                ReadDirState::Done => return Ok(None),
                ReadDirState::Reading(task) => {
                    // Await by reference; a cancelled call leaves the task here.
                    let batch = task.await;
                    self.buffered = batch.entries;
                    self.state = match batch.remainder {
                        Some(read_dir) => ReadDirState::Ready(read_dir, READ_DIR_BATCH_SIZE),
                        None => ReadDirState::Done,
                    };
                }
                ReadDirState::Ready(_, _) => {
                    let ReadDirState::Ready(read_dir, limit) =
                        mem::replace(&mut self.state, ReadDirState::Done)
                    else {
                        unreachable!()
                    };
                    let buffered = mem::take(&mut self.buffered);
                    self.state = ReadDirState::Reading(rt::spawn_blocking(move || {
                        read_batch(read_dir, buffered, limit, DirEntry::from_std)
                    }));
                }
            }
        }
    }
}
