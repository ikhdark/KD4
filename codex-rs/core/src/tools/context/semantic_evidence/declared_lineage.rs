//! Owns reading an evidence lineage that a producer declared about itself.

use serde_json::Value as JsonValue;

pub(crate) fn declared_lineage_evidence(raw_output: &[u8]) -> Option<JsonValue> {
    declared_lineage_evidence_with_integrity(raw_output, false)
}

pub(crate) fn declared_file_lineage_evidence(raw_output: &[u8]) -> Option<JsonValue> {
    declared_lineage_evidence_with_integrity(raw_output, true)
}

fn declared_lineage_evidence_with_integrity(
    raw_output: &[u8],
    require_content_hash: bool,
) -> Option<JsonValue> {
    // Self-declared attribution is descriptive only. Even a valid checksum
    // establishes document consistency, not a trusted producer relationship.
    // Consumers must retain native content identity for novelty/convergence.
    const KEY: &[u8] = b"\"evidence_lineage\"";
    if !raw_output.windows(KEY.len()).any(|window| window == KEY) {
        return None;
    }
    let mut body = None;
    let mut value: JsonValue = serde_json::from_slice(raw_output).ok().or_else(|| {
        // Human-readable reports carry one explicit header, not arbitrary JSON
        // found in quoted source or examples elsewhere in the document.
        let (header, contents) = std::str::from_utf8(raw_output).ok()?.split_once('\n')?;
        body = Some(contents.as_bytes());
        let header = header.strip_suffix('\r').unwrap_or(header);
        serde_json::from_str(
            header
                .strip_prefix("<!-- codex-evidence: ")?
                .strip_suffix(" -->")?,
        )
        .ok()
    })?;
    let lineage = value.as_object_mut()?.remove("evidence_lineage")?;
    if require_content_hash || lineage.get("content_sha256").is_some() {
        let expected = lineage.get("content_sha256")?.as_str()?;
        let actual = match body {
            Some(body) => crate::tool_history::sha256(body),
            None => {
                // File producers use compact UTF-8 JSON with recursively
                // sorted keys, excluding the top-level lineage metadata.
                value.sort_all_objects();
                crate::tool_history::sha256(&serde_json::to_vec(&value).ok()?)
            }
        };
        if expected != actual {
            return None;
        }
    }
    let source = lineage.get("source")?.as_str().filter(|source| {
        !source.is_empty() && !matches!(*source, "read_file" | "artifact" | "workspace-command")
    })?;
    let identity = lineage
        .get("identity")
        .filter(|identity| !identity.is_null())?;
    Some(serde_json::json!({
        "source": source,
        "scope": lineage.get("scope").cloned().unwrap_or(JsonValue::Null),
        "identity": identity,
    }))
}
