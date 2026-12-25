//! Owns the compact identity of an emitted JSONL record.

/// A compact, collision-resistant identity for untracked JSONL item IDs and emitted
/// records. Stream serialized bytes into the digest instead of retaining bodies.
#[derive(Default)]
pub(crate) struct EvidenceDigest(sha2::Sha256);

impl std::io::Write for EvidenceDigest {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        use sha2::Digest;
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl EvidenceDigest {
    pub(crate) fn of_text(text: &str) -> [u8; 32] {
        use sha2::Digest;
        sha2::Sha256::digest(text.as_bytes()).into()
    }

    pub(crate) fn of_record(record: &impl serde::Serialize) -> Option<[u8; 32]> {
        use sha2::Digest;
        let mut writer = Self::default();
        serde_json::to_writer(&mut writer, record).ok()?;
        Some(writer.0.finalize().into())
    }
}
