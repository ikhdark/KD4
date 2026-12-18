//! Count the complete serialized result while retaining bounded excerpts.

pub(super) struct BoundedJsonWriter {
    bytes: Vec<u8>,
    pub(super) tail: std::collections::VecDeque<u8>,
    pub(super) total_bytes: usize,
    pub(super) limit: usize,
    pub(super) tail_limit: usize,
}

impl BoundedJsonWriter {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(limit.min(128)),
            tail: std::collections::VecDeque::new(),
            total_bytes: 0,
            limit,
            tail_limit: 0,
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "Bytes are validated and truncated to the valid UTF-8 prefix immediately before conversion"
    )]
    pub(super) fn finish(self) -> (String, bool, usize) {
        let mut bytes = self.bytes;
        let mut truncated = self.total_bytes > bytes.len();
        if let Err(error) = std::str::from_utf8(&bytes) {
            bytes.truncate(error.valid_up_to());
            truncated = true;
        }
        (
            String::from_utf8(bytes).expect("validated UTF-8 prefix"),
            truncated,
            self.total_bytes,
        )
    }
}

impl std::io::Write for BoundedJsonWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.total_bytes = self.total_bytes.saturating_add(buffer.len());
        let remaining = self.limit.saturating_sub(self.bytes.len());
        self.bytes
            .extend_from_slice(&buffer[..buffer.len().min(remaining)]);
        if self.tail_limit != 0 {
            let buffer = &buffer[buffer.len().saturating_sub(self.tail_limit)..];
            let discard = (self.tail.len() + buffer.len()).saturating_sub(self.tail_limit);
            self.tail.drain(..discard);
            self.tail.extend(buffer);
        }
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
