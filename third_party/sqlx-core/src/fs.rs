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

#[cfg(all(test, feature = "_rt-tokio"))]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use std::collections::BTreeSet;
    use std::fs;
    use std::sync::mpsc;

    #[test]
    fn read_dir_resumes_after_cancelled_next_and_buffers_a_batch() {
        let temp = tempfile::tempdir().unwrap();
        let expected: BTreeSet<_> = (0..READ_DIR_BATCH_SIZE + 4)
            .map(|i| {
                let name = OsString::from(format!("entry-{i}"));
                fs::write(temp.path().join(&name), b"x").unwrap();
                name
            })
            .collect();

        tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                let mut dir = read_dir(temp.path().to_owned()).await.unwrap();
                let (entered, wait_for_worker) = tokio::sync::oneshot::channel();
                let (release, wait_for_release) = mpsc::channel();
                let blocker = tokio::task::spawn_blocking(move || {
                    let _ = entered.send(());
                    let _ = wait_for_release.recv();
                });
                wait_for_worker.await.unwrap();
                let cancelled = dir.next().now_or_never();
                release.send(()).unwrap();
                blocker.await.unwrap();
                assert!(cancelled.is_none(), "the blocking task was queued");

                let first = dir.next().await.unwrap().expect("resume first entry");
                assert!(dir.buffered.is_empty(), "first call does not prefetch");

                let second = dir.next().await.unwrap().unwrap();
                assert_eq!(dir.buffered.len(), READ_DIR_BATCH_SIZE - 1);

                let mut seen = BTreeSet::new();
                for entry in [first, second] {
                    assert_eq!(entry.metadata.len(), 1);
                    assert!(seen.insert(entry.file_name));
                }
                while let Some(entry) = dir.next().await.unwrap() {
                    assert_eq!(entry.path, temp.path().join(&entry.file_name));
                    assert_eq!(entry.metadata.len(), 1);
                    assert!(seen.insert(entry.file_name), "duplicate entry");
                }

                assert_eq!(seen, expected);
                assert!(dir.next().now_or_never().unwrap().unwrap().is_none());
            });
    }

    #[test]
    fn read_dir_reports_metadata_error_then_resumes() {
        let temp = tempfile::tempdir().unwrap();
        for name in ["a", "b", "c", "d", "e"] {
            fs::write(temp.path().join(name), b"").unwrap();
        }

        rt::test_block_on(async {
            let path = temp.path().to_owned();
            let missing = path.join("not-present");
            let mut dir = read_dir(path).await.unwrap();
            let ReadDirState::Ready(read_dir, _) = mem::replace(&mut dir.state, ReadDirState::Done)
            else {
                unreachable!()
            };
            dir.state = ReadDirState::Reading(rt::spawn_blocking(move || {
                let mut n = 0;
                read_batch(read_dir, VecDeque::new(), READ_DIR_BATCH_SIZE, |entry| {
                    n += 1;
                    if n == 2 {
                        // Windows caches ordinary DirEntry metadata; inject one
                        // failed lookup through the real filesystem instead.
                        fs::metadata(&missing)?;
                    }
                    DirEntry::from_std(entry)
                })
            }));

            let first = dir.next().await.unwrap().expect("entry before the error");
            match dir.next().await {
                Err(error) => assert_eq!(error.kind(), io::ErrorKind::NotFound),
                _ => panic!("expected metadata error"),
            }
            let mut seen = BTreeSet::from([first.file_name]);
            while let Some(entry) = dir.next().await.unwrap() {
                assert!(seen.insert(entry.file_name), "duplicate entry");
            }
            assert_eq!(seen.len(), 4);
            assert!(dir.next().await.unwrap().is_none());
        });
    }
}
