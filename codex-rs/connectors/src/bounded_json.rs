//! Owns size-bounded reads and writes of one JSON file.
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;

use serde::Serialize;

// The persisted encoding can grow beyond the aggregate wire body (for example,
// due to escaping). Keep the existing catalog allowance for cache snapshots.
const MAX_CACHE_BYTES: u64 = 128 * 1024 * 1024;

fn over_budget(label: &str) -> io::Error {
    io::Error::new(io::ErrorKind::FileTooLarge, format!("{label} exceeds its size budget"))
}

/// `label` names the file in the error for one that is too large.
pub fn read(path: &Path, label: &str) -> io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    if file.metadata()?.len() > MAX_CACHE_BYTES {
        return Err(over_budget(label));
    }
    let mut bytes = Vec::new();
    file.take(MAX_CACHE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CACHE_BYTES {
        return Err(over_budget(label));
    }
    Ok(bytes)
}

pub fn write(path: &Path, label: &str, value: &impl Serialize, pretty: bool) -> io::Result<()> {
    codex_file_system::write_atomically_with(path, |file| {
        let mut writer = BoundedWriter {
            out: BufWriter::new(file),
            remaining: MAX_CACHE_BYTES,
            label,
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

struct BoundedWriter<'a, W> {
    out: W,
    remaining: u64,
    label: &'a str,
}

impl<W: Write> Write for BoundedWriter<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(over_budget(self.label));
        }
        let written = self.out.write(bytes)?;
        self.remaining -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}
