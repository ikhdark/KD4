//! Inventory accepts exported envelopes as well as the writer's compact format.
use super::super::{KIND, MAX_PAYLOAD_BYTES, replay_chunks};
use super::{CapacityLimit, Inventory, InventoryBudget, Key, capacity_error};
use std::fs::File;
use std::io::{self, BufRead, Read, Seek};
use std::path::Path;

pub(super) fn plain_alternate(
    path: &Path,
    file: &mut File,
    budget: &InventoryBudget,
) -> io::Result<bool> {
    // The explicit-path reader treats noncanonical suffixes as plain files.
    // Only bypass decoding for positive JSON evidence, never on a decoder error.
    if path
        .file_name()
        .is_some_and(|n| n.as_encoded_bytes().ends_with(b".jsonl.zst"))
    {
        return Ok(false);
    }
    let mut prefix = [0; 8192];
    let mut remaining = budget.mark_bytes_left.get();
    loop {
        budget.yield_if_busy()?;
        let n = file.read(&mut prefix)?;
        remaining = remaining
            .checked_sub(n as u64)
            .ok_or_else(|| capacity_error(CapacityLimit::DecodedBytes, path))?;
        let trimmed = prefix[..n].trim_ascii_start();
        if n == 0 || !trimmed.is_empty() {
            file.rewind()?;
            return Ok(trimmed.starts_with(b"{"));
        }
    }
}

pub(super) fn possible_reference(line: &[u8]) -> bool {
    // Like KDR, parse bytes: unknown members may contain non-UTF8 bytes
    // or deeper nesting than a fully materialized serde_json::Value accepts.
    match std::str::from_utf8(line) {
        Ok(text) if text.contains(KIND) => return true,
        Ok(text) if !text.contains("\\u") => return false,
        _ => {}
    }
    matches!(envelope_kind(line), Ok(kind) if kind == KIND)
}

fn envelope_kind(line: &[u8]) -> serde_json::Result<String> {
    #[derive(serde::Deserialize)]
    struct Envelope {
        #[serde(rename = "type")]
        kind: String,
    }
    serde_json::from_slice::<Envelope>(line).map(|record| record.kind)
}

pub(super) fn mark(
    mut reader: impl BufRead,
    path: &Path,
    retained: &mut Inventory,
    history: bool,
) -> io::Result<()> {
    // Do not use INLINE_BYTES as a liveness cutoff: KDR also accepts padded
    // and reserialized exports. Fail closed instead of skipping an oversized line.
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader
            .by_ref()
            .take(MAX_PAYLOAD_BYTES + 1)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            return Ok(());
        }
        if n as u64 > MAX_PAYLOAD_BYTES {
            return Err(capacity_error(CapacityLimit::RecordBytes, path));
        }
        if !possible_reference(&line) {
            continue;
        }
        // Avoid materializing arbitrarily large unrelated tool results. Refuse
        // an ambiguous large reference rather than treating it as absent.
        if n > 1024 * 1024 {
            if matches!(envelope_kind(&line), Ok(kind) if kind != KIND) {
                continue;
            }
            return Err(capacity_error(CapacityLimit::RecordBytes, path));
        }
        let Ok(record) = serde_json::from_slice::<serde_json::Value>(&line) else {
            if history
                || path.extension().is_some_and(|s| s == "jsonl" || s == "zst")
                || matches!(envelope_kind(&line), Ok(kind) if kind == KIND)
            {
                return Err(io::Error::other(
                    "ambiguous payload reference; sweep skipped",
                ));
            }
            // Non-rollout root siblings can mention the tag in arbitrary text.
            continue;
        };
        if record["type"] != KIND {
            continue;
        }
        let payload = &record["payload"];
        let hash = payload["sha256"]
            .as_str()
            .ok_or_else(|| io::Error::other("invalid payload reference; sweep skipped"))?;
        let mut digest = [0; 32];
        hex::decode_to_slice(hash, &mut digest).map_err(io::Error::other)?;
        // A legacy plain body may shadow a chunk manifest. Retain both.
        retained.retain(Key::Plain(digest))?;
        if let Some(blocks) = replay_chunks::manifest(payload)? {
            for (hash, _, _) in blocks {
                hex::decode_to_slice(hash, &mut digest).map_err(io::Error::other)?;
                retained.retain(Key::Chunk(digest))?;
            }
        }
    }
}
