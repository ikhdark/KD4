//! Owns counting serialized bytes without retaining them.

/// Counts serialized bytes without retaining them.
#[derive(Default)]
pub(crate) struct JsonByteCounter {
    pub(crate) bytes: usize,
}

impl std::io::Write for JsonByteCounter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.bytes = self.bytes.saturating_add(buffer.len());
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
