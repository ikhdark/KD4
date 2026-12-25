//! Owns measuring escaped JSON against a byte limit.

use serde::Serialize;

/// Measure escaped JSON for a tool preview without retaining it or traversing
/// the rest of an oversized candidate. Each caller owns its envelope costs.
pub(crate) fn encoded_size_at_most(value: &impl Serialize, remaining: usize) -> Option<usize> {
    struct SizeWriter(usize);
    impl std::io::Write for SizeWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.checked_sub(bytes.len()).ok_or_else(|| {
                std::io::Error::from(std::io::ErrorKind::FileTooLarge)
            })?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = SizeWriter(remaining);
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(remaining - writer.0)
}
