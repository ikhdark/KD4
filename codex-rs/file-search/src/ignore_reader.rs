use std::fmt;
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

const MAX_IGNORE_FILE_BYTES: usize = 512 * 1024;
const MAX_IGNORE_SESSION_BYTES: usize = 8 * 1024 * 1024;
const MAX_IGNORE_SESSION_LINES: usize = 100_000;

pub(super) struct SearchIgnoreReader {
    cancelled: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    usage: Mutex<(usize, usize)>,
}

impl fmt::Debug for SearchIgnoreReader {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("SearchIgnoreReader").finish_non_exhaustive()
    }
}

impl SearchIgnoreReader {
    pub(super) fn new(cancelled: Arc<AtomicBool>, shutdown: Arc<AtomicBool>) -> Self {
        Self {
            cancelled,
            shutdown,
            usage: Mutex::new((0, 0)),
        }
    }

    fn read_bounded(&self, path: &Path) -> io::Result<Vec<u8>> {
        ignore::gitignore::IgnoreFileReader::check(self)?;
        let (mut file, metadata) = codex_file_system::open_regular_file_for_read(path)?;
        let mut usage = self
            .usage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let max_bytes = MAX_IGNORE_FILE_BYTES.min(MAX_IGNORE_SESSION_BYTES.saturating_sub(usage.0));
        let budget_error = || io::Error::other("ignore file byte or rule budget exceeded");
        if metadata.len() > max_bytes as u64 {
            return Err(budget_error());
        }
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 8 * 1024];
        loop {
            ignore::gitignore::IgnoreFileReader::check(self)?;
            let len = buffer.len().min(max_bytes - bytes.len() + 1);
            let read = file.read(&mut buffer[..len])?;
            if read == 0 {
                break;
            }
            let chunk = &buffer[..read];
            usage.0 += read;
            usage.1 += chunk.iter().filter(|byte| **byte == b'\n').count();
            if bytes.len() + read > max_bytes || usage.1 > MAX_IGNORE_SESSION_LINES {
                return Err(budget_error());
            }
            bytes.extend_from_slice(chunk);
        }
        if bytes.last().is_some_and(|byte| *byte != b'\n') {
            usage.1 += 1;
            if usage.1 > MAX_IGNORE_SESSION_LINES {
                return Err(budget_error());
            }
        }
        Ok(bytes)
    }
}

impl ignore::gitignore::IgnoreFileReader for SearchIgnoreReader {
    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        // The matcher returns reader failures to the walk owner with path
        // context. Record each failure there, never once here and once there.
        self.read_bounded(path)
    }

    fn check(&self) -> io::Result<()> {
        if self.cancelled.load(Ordering::Relaxed) || self.shutdown.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "ignore loading was cancelled",
            ));
        }
        Ok(())
    }
}
