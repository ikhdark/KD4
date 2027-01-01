//! Stream views of a plain command log. The mixed log is the only payload.

use std::fs::File;
use std::io::Read;
use std::os::windows::fs::FileExt;
use std::path::Path;

use codex_protocol::protocol::ExecOutputStream;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::{ReadToolOutputError, ToolOutputArtifactId};

/// A view is a distinct coordinate space for delivery, pagination and history.
/// Only the validated UUID is a storage key. Never use the suffix as a path.
pub fn parse_handle(value: &str) -> Option<(ToolOutputArtifactId, Option<ExecOutputStream>)> {
    let (id, stream) = match value.split_once(':') {
        None => (value, None),
        Some((id, "stdout")) => (id, Some(ExecOutputStream::Stdout)),
        Some((id, "stderr")) => (id, Some(ExecOutputStream::Stderr)),
        Some(_) => return None,
    };
    Some((ToolOutputArtifactId::parse_canonical(id)?, stream))
}

// Each entry ends one coalesced run in the mixed file. Its high bit is the
// pipe tag. Bound even alternating one-byte reads; if the index fills, keep
// the legacy mixed capture intact and do not advertise a partial index.
const STDERR: u32 = 1 << 31;
const _: () = assert!(crate::MAX_COMMAND_LOG_BYTES < STDERR as u64);
const MAX_SPANS: usize = 1024 * 1024;
const INLINE_SPANS: usize = 128;
// A JSON array of u32s needs at most ten digits and a delimiter per entry.
const MAX_INDEX_BYTES: u64 = (MAX_SPANS * 11 + 1) as u64;

fn pipe(stream: &ExecOutputStream) -> usize {
    match stream {
        ExecOutputStream::Stdout => 0,
        ExecOutputStream::Stderr => 1,
    }
}

#[derive(Debug, Default)]
pub(crate) struct StreamIndex {
    ends: Vec<u32>,
    digests: [Sha256; 2],
    omitted: [u64; 2],
}

impl StreamIndex {
    fn indexed_bytes(&self) -> u64 {
        u64::from(self.ends.last().copied().unwrap_or_default() & !STDERR)
    }

    /// Account only the bytes that the existing sink admitted. An untagged
    /// prefix (e.g. a copied legacy log) cannot be assigned to either pipe.
    pub(crate) fn record(
        &mut self, offset: u64, stream: &ExecOutputStream, kept: &[u8], omitted: usize,
    ) {
        if self.indexed_bytes() != offset { return; }
        let index = pipe(stream);
        self.omitted[index] = self.omitted[index].saturating_add(omitted as u64);
        if kept.is_empty() { return; }
        let tag = if index == 0 { 0 } else { STDERR };
        let end = (offset + kept.len() as u64) as u32 | tag;
        if let Some(previous) = self.ends.last_mut().filter(|last| **last & STDERR == tag) {
            *previous = end;
        } else if self.ends.len() < MAX_SPANS {
            self.ends.push(end);
        } else {
            self.ends.clear();
            return;
        }
        self.digests[index].update(kept);
    }

    /// Commit overflow metadata before the terminal marker. A missing or
    /// failed index cannot invalidate the original mixed log's status.
    pub(crate) fn publish(&self, path: &Path, status: &mut Value) -> std::io::Result<()> {
        if self.ends.is_empty() || status["bytes"].as_u64() != Some(self.indexed_bytes()) {
            return Ok(());
        }
        let mut index = serde_json::json!({
            "sha256": self.digests.each_ref().map(|digest| hex::encode(digest.clone().finalize())),
            "omitted": self.omitted,
        });
        if self.ends.len() <= INLINE_SPANS {
            index["ends"] = serde_json::json!(self.ends);
        } else {
            let bytes = serde_json::to_vec(&self.ends)?;
            codex_file_system::write_bytes_atomically(&crate::logical_metadata_path(path), &bytes)?;
            index["ends_sha256"] = hex::encode(Sha256::digest(&bytes)).into();
        }
        status["pipes"] = index;
        Ok(())
    }
}

const NO_PIPE_INDEX: &str =
    "This capture has no separate pipe index. The original command UUID selects mixed output only; do not replay its producer.";
const INVALID_PIPE_INDEX: &str =
    "The pipe index does not match the retained command log. Do not treat mixed output as a separate stream.";

fn invalid() -> ReadToolOutputError {
    ReadToolOutputError::Corrupt(INVALID_PIPE_INDEX.into())
}

/// End coordinates in the selected pipe and the corresponding mixed log.
pub(crate) struct PipeView {
    spans: Vec<(u32, u32)>,
    pub(crate) sha256: String,
    pub(crate) omitted: u64,
}

impl PipeView {
    pub(crate) fn open(
        path: &Path,
        status: &Value,
        stream: &ExecOutputStream,
        cancellation: Option<&CancellationToken>,
    ) -> Result<Self, ReadToolOutputError> {
        let index = status.get("pipes").ok_or_else(||
            ReadToolOutputError::InvalidRange(NO_PIPE_INDEX.into()))?;
        let ends: Vec<u32> = if let Some(digest) = index["ends_sha256"].as_str() {
            let (mut file, size) = crate::open_regular_artifact(&crate::logical_metadata_path(path))
                .map_err(|_| invalid())?;
            if size > MAX_INDEX_BYTES { return Err(invalid()); }
            let mut bytes = vec![0; size as usize];
            for chunk in bytes.chunks_mut(64 * 1024) {
                crate::check_selection_cancelled(cancellation)?;
                file.read_exact(chunk).map_err(ReadToolOutputError::read_failed)?;
            }
            if hex::encode(Sha256::digest(&bytes)) != digest { return Err(invalid()); }
            serde_json::from_slice(&bytes).map_err(|_| invalid())?
        } else {
            serde_json::from_value(index["ends"].clone()).map_err(|_| invalid())?
        };
        if ends.is_empty() || ends.len() > MAX_SPANS { return Err(invalid()); }
        let selected = pipe(stream);
        let sha256 = index["sha256"][selected].as_str()
            .filter(|value| codex_utils_string::is_sha256_hex(value)).ok_or_else(invalid)?;
        let omitted: [u64; 2] = serde_json::from_value(index["omitted"].clone()).map_err(|_| invalid())?;
        if omitted[0].saturating_add(omitted[1])
            != status["ceiling"]["omitted_bytes"].as_u64().unwrap_or_default()
        {
            return Err(invalid());
        }
        let mut spans = Vec::new();
        let mut length = 0;
        let mut mixed = 0;
        for (i, entry) in ends.into_iter().enumerate() {
            if i % 4096 == 0 { crate::check_selection_cancelled(cancellation)?; }
            let end = entry & !STDERR;
            if end <= mixed { return Err(invalid()); }
            if usize::from(entry & STDERR != 0) == selected {
                length += end - mixed;
                spans.push((length, end));
            }
            mixed = end;
        }
        if status["bytes"].as_u64() != Some(u64::from(mixed)) { return Err(invalid()); }
        Ok(Self { spans, sha256: sha256.to_owned(), omitted: omitted[selected] })
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.spans.last().map_or(0, |&(end, _)| u64::from(end))
    }

    /// Read at most one span, never a byte from the other pipe.
    pub(crate) fn read_at(&self, file: &File, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let i = self.spans.partition_point(|&(end, _)| u64::from(end) <= offset);
        let Some(&(end, mixed_end)) = self.spans.get(i) else { return Ok(0); };
        let remaining = u64::from(end) - offset;
        let count = buf.len().min(remaining as usize);
        file.seek_read(&mut buf[..count], u64::from(mixed_end) - remaining)
    }
}
