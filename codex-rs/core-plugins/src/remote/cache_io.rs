//! Size-bounded persistence for remote plugin cache snapshots.
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;

use serde::Serialize;

// The persisted encoding can grow beyond the aggregate wire body (for example,
// due to escaping). Keep the existing catalog allowance for cache snapshots.
const MAX_CACHE_BYTES: u64 = 128 * 1024 * 1024;

fn over_budget() -> io::Error {
    io::Error::new(io::ErrorKind::FileTooLarge, "remote plugin cache exceeds its size budget")
}

pub(super) fn read(path: &Path) -> io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    if file.metadata()?.len() > MAX_CACHE_BYTES {
        return Err(over_budget());
    }
    let mut bytes = Vec::new();
    file.take(MAX_CACHE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CACHE_BYTES {
        return Err(over_budget());
    }
    Ok(bytes)
}

pub(super) fn write(path: &Path, value: &impl Serialize, pretty: bool) -> io::Result<()> {
    codex_file_system::write_atomically_with(path, |file| {
        let mut writer = BoundedWriter {
            out: BufWriter::new(file),
            remaining: MAX_CACHE_BYTES,
        };
        if pretty {
            serde_json::to_writer_pretty(&mut writer, value)?;
            writer.write_all(b"\n")?;
        } else {
            serde_json::to_writer(&mut writer, value)?;
        }
        writer.flush()
    })
}

struct BoundedWriter<W> {
    out: W,
    remaining: u64,
}

impl<W: Write> Write for BoundedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(over_budget());
        }
        let written = self.out.write(bytes)?;
        self.remaining -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}
