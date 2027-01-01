//! Owns JSON and JSONL rows of a file that is too large for a snapshot.

use std::io::{BufReader, Read};

use codex_protocol::artifact::script_pages::serialized_len;
use sha2::{Digest, Sha256};

use super::scan::{Reader, SCAN_BYTES};
use crate::{ToolOutputSelector as Selector, ToolOutputSelectorResult as Row};

/// Everything that the rows were decoded from, so that `Reader::settle` can check it.
struct Hashed<R> {
    inner: R,
    digest: Sha256,
    bytes: usize,
}

impl<R: Read> Read for Hashed<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.digest.update(&buf[..read]);
        self.bytes += read;
        Ok(read)
    }
}

pub(super) async fn select(
    reader: &mut Reader<'_>, selector: &Selector, size: u64, remaining: &mut usize,
) -> Result<Row, String> {
    if size > SCAN_BYTES {
        return Ok(crate::invalid_selector_result(selector.clone(), super::scan::scan_too_large()));
    }
    let path = reader.path.to_abs_path().map_err(|error| error.to_string())?;
    let (selector, cancellation, available) = (selector.clone(), reader.cancellation_token.clone(), *remaining);
    let (row, bytes, digest) = tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(path.as_path()).map_err(crate::structured::row_read_failed)?;
        let mut source = Hashed { inner: file.take(size), digest: Sha256::new(), bytes: 0 };
        let row = crate::structured::select_cancellable(
            BufReader::with_capacity(1024 * 1024, &mut source), selector, true, Some(&cancellation),
            |frame| serialized_len(frame).map_or(0, |bytes| available.saturating_sub(bytes)),
        );
        Ok::<_, String>((row, source.bytes, source.digest.finalize().into()))
    }).await.map_err(|error| error.to_string())??;
    reader.record_stream(bytes, digest);
    *remaining = remaining.saturating_sub(crate::recovery_source_charge(&row) as usize);
    Ok(row)
}