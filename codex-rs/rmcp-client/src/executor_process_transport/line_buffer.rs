//! Owns bounded reassembly of newline-delimited frames.

use bytes::BytesMut;
use memchr::memchr;

#[derive(Default)]
pub(super) struct LineBuffer {
    bytes: BytesMut,
    /// Prefix already scanned and known not to contain a newline.
    scanned_len: usize,
    /// Length of the unterminated line at the end of `bytes`.
    trailing_line_len: usize,
}

impl LineBuffer {
    pub(super) fn extend_from_slice(
        &mut self,
        bytes: &[u8],
        max_line_bytes: usize,
    ) -> Result<(), LineLimitExceeded> {
        let mut trailing_line_len = self.trailing_line_len;
        let mut remaining = bytes;
        while let Some(newline_index) = memchr(b'\n', remaining) {
            if trailing_line_len.saturating_add(newline_index) > max_line_bytes {
                return Err(LineLimitExceeded);
            }
            trailing_line_len = 0;
            remaining = &remaining[newline_index + 1..];
        }
        trailing_line_len = trailing_line_len.saturating_add(remaining.len());
        if trailing_line_len > max_line_bytes {
            return Err(LineLimitExceeded);
        }

        self.bytes.extend_from_slice(bytes);
        self.trailing_line_len = trailing_line_len;
        Ok(())
    }

    pub(super) fn take_line(&mut self) -> Option<BytesMut> {
        let Some(relative_index) = memchr(b'\n', &self.bytes[self.scanned_len..]) else {
            self.scanned_len = self.bytes.len();
            return None;
        };

        let newline_index = self.scanned_len + relative_index;
        let mut line = self.bytes.split_to(newline_index + 1);
        line.truncate(newline_index);
        self.scanned_len = 0;
        Some(line)
    }

    pub(super) fn take_remaining(&mut self) -> Option<BytesMut> {
        if self.bytes.is_empty() {
            return None;
        }

        self.scanned_len = 0;
        self.trailing_line_len = 0;
        Some(self.bytes.split())
    }

    pub(super) fn clear(&mut self) {
        self.bytes.clear();
        self.scanned_len = 0;
        self.trailing_line_len = 0;
    }
}

#[derive(Debug)]
pub(super) struct LineLimitExceeded;
