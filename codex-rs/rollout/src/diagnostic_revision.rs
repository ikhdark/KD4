//! Content-free index revisions. Payload references include their existing
//! content digests; this never rereads or rehashes payload artifacts.
use sha2::{Digest, Sha256};

#[derive(Default)]
pub(crate) struct Revision {
    hash: Sha256,
    records: u64,
    bytes: u64,
}
impl Revision {
    pub(crate) fn push(&mut self, line: &str, terminated: bool) {
        self.hash.update((line.len() as u64).to_le_bytes());
        self.hash.update(line.as_bytes());
        self.hash.update([u8::from(terminated)]);
        self.records = self.records.saturating_add(1);
        self.bytes = self.bytes.saturating_add(line.len() as u64);
    }
    /// Extend the exact reader framing on the blocking encoder. A failed
    /// transaction drops this candidate instead of advancing the checkpoint.
    pub(crate) fn append(mut self, bytes: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(bytes).ok()?;
        for line in text.strip_suffix('\n')?.split('\n') {
            self.push(line.strip_suffix('\r').unwrap_or(line), true);
        }
        Some(self)
    }

    pub(crate) fn observed(&self) -> (crate::history_gap::Digest, u64) {
        (crate::history_gap::Digest(self.hash.clone().finalize().into()), self.records)
    }
    pub(crate) fn value(&self) -> serde_json::Value {
        serde_json::json!({"scheme":"normalized_utf8_index_records_v1",
            "sha256":hex::encode(self.hash.clone().finalize()),
            "records":self.records, "content_bytes":self.bytes,
            "scope":"index_records_before_payload_hydration; not_payload_bytes_or_state_db"})
    }
}

/// A writer checkpoint describes the ordered prefix, not a snapshot of
/// independently appended bytes or a new read of the file at sync time.
pub(crate) fn checkpoint(
    synced: bool,
    materialized: bool,
    observed_end: Option<u64>,
    prefix: Option<&(u64, Revision)>,
) -> serde_json::Value {
    let reason = if !synced {
        "durability_not_confirmed"
    } else if !materialized {
        "index_not_materialized"
    } else if let Some((end, revision)) = prefix {
        if observed_end == Some(*end) {
            return serde_json::json!({
                "available": true,
                "index_bytes": end,
                "revision": revision.value(),
                "scope": "ordered_append_prefix_not_a_disk_reread",
            });
        }
        "index_length_changed_or_unknown"
    } else {
        "index_prefix_unobserved_or_repaired"
    };
    serde_json::json!({"available": false, "reason": reason})
}

pub(crate) fn store_id(path: &std::path::Path) -> String {
    hex::encode(Sha256::digest(
        crate::compression::plain_rollout_path(path)
            .to_string_lossy()
            .as_bytes(),
    ))
}
