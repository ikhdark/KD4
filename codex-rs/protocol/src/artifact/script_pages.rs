//! Bounded delivery of one native snapshot response to a script. Pages are
//! fragments of one JSON document, not independently parsed selector results.

use std::io;
use std::io::Write;

pub const MAX_INLINE_RUNTIME_RESULT_BYTES: usize = 32 * 1024 * 1024;
pub const PAGE_BYTES: usize = 1024 * 1024;
pub const METADATA_RESERVE: usize = 128 * 1024;
pub const CONTENT_BYTES: usize = PAGE_BYTES - METADATA_RESERVE;

/// Account for escapes without allocating a second copy of a large selection.
pub fn serialized_len(value: &(impl serde::Serialize + ?Sized)) -> serde_json::Result<usize> {
    #[derive(Default)]
    struct Count(usize);
    impl Write for Count {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self
                .0
                .checked_add(bytes.len())
                .ok_or_else(|| io::Error::other("serialized byte count overflowed"))?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count::default();
    serde_json::to_writer(&mut count, value)?;
    Ok(count.0)
}

struct Pages<F> {
    pending: Vec<u8>,
    emit: F,
}

impl<F: FnMut(&str) -> io::Result<()>> Write for Pages<F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let take = bytes.len().min(CONTENT_BYTES - self.pending.len());
        self.pending.extend_from_slice(&bytes[..take]);
        if self.pending.len() == CONTENT_BYTES {
            // The wire split may bisect a scalar, a JSON escape, or a number.
            // Only scalars need to be whole before crossing the UTF-16 bridge.
            let prefix = match std::str::from_utf8(&self.pending) {
                Ok(text) => text,
                Err(error) if error.error_len().is_none() => {
                    std::str::from_utf8(&self.pending[..error.valid_up_to()])
                        .map_err(io::Error::other)?
                }
                Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData, error)),
            };
            (self.emit)(prefix)?;
            self.pending.drain(..prefix.len());
        }
        Ok(take)
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.pending.is_empty() {
            (self.emit)(std::str::from_utf8(&self.pending).map_err(io::Error::other)?)?;
            self.pending.clear();
        }
        Ok(())
    }
}

/// Finish the complete stream or fail the enclosing call. No file access,
/// artifact replay, or additional tool authority is involved.
pub fn write(
    value: &impl serde::Serialize,
    emit: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<()> {
    let mut pages = Pages {
        pending: Vec::new(),
        emit,
    };
    serde_json::to_writer(&mut pages, value)?;
    pages.flush()
}
