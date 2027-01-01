//! Freeze a single oversized observation into linked, independently recoverable pages.

use super::Session;
use crate::tools::context::encoded_size_at_most;
use codex_tool_artifacts::byte_recovery_recipe;
use codex_tool_artifacts::recovery_recipe;
use codex_tools::CanonicalToolResult;
use serde_json::Value;
use serde_json::json;
use sha2::Digest;
use std::sync::Arc;

const PAGE_RECOVERY: &str = concat!(
    "This observation exceeds the snapshot limit. Use each pages group's first.recovery, ",
    "follow structured continuations on that artifact, then /next for the next artifact. ",
    "Page intervals are zero-based, end exclusive. Missing intervals and detail_gap are unresolved, not empty. ",
    "Read detail_pointer on its page artifact or follow detail_recovery. ",
    "Do not combine separate resume-state reads; no new control authority is granted.",
);
const GROUPS: [&str; 6] = [
    "operations", "current_process_owner", "unresolved_invocations",
    "retained_evidence", "call_arguments", "work_graph",
];
// Leave room for the linked-page envelope and oversized rows' index entries.
// A single large row must never strand later rows behind a structured selector
// which cannot fit the first result.
const PAGE_BYTES: usize = super::RESUME_INVENTORY_MAX_BYTES / 2;
const ROW_BYTES: usize = 3 * 1024;

async fn retain(session: &Arc<Session>, origin: &str, canonical: CanonicalToolResult) -> Option<String> {
    let bytes = canonical.exact_bytes;
    let artifact = session.create_source_snapshot_artifact(
        origin.to_owned(), Arc::new(canonical), None,
    ).await;
    artifact.artifact_id().filter(|_| {
        artifact.complete && artifact.retained_bytes == bytes && artifact.unavailable_ranges.is_empty()
    })
}

fn identity(row: &Value) -> Value {
    let mut stub = json!({});
    for key in ["rollout_item_index", "occurrence", "call_id", "session_id", "incarnation",
        "artifact_id", "outcome", "status", "name", "bytes", "sha256"]
    {
        if let Some(field) = row.get(key)
            && encoded_size_at_most(field, 192).is_some()
        {
            stub[key] = field.clone();
        }
    }
    stub
}

#[expect(clippy::expect_used, reason = "The loop checks for a last row, and a JSON value always serializes to UTF-8")]
async fn freeze_group(session: &Arc<Session>, origin: &str, mut pending: Vec<Value>) -> Value {
    let total = pending.len();
    let mut retained = 0;
    let mut detail_gaps = 0;
    let mut next = Value::Null;
    let mut digest = sha2::Sha256::new();
    // Freeze from the end so every link targets an already committed page.
    // A failed retention leaves a visible hole, not a dangling pointer or a
    // reason to rebuild the observation from possibly changed live owners.
    while !pending.is_empty() {
        let end = pending.len();
        let mut remaining = PAGE_BYTES;
        let mut rows = Vec::new();
        let mut details = Vec::new();
        let mut page_detail_gaps = 0;
        while let Some(row) = pending.last() {
            let size = encoded_size_at_most(row, remaining);
            if size.is_none() && !rows.is_empty() {
                break;
            }
            let row = pending.pop().expect("non-empty page input");
            let bytes = serde_json::to_vec(&row).expect("serializable inventory row");
            digest.update(bytes.len().to_le_bytes());
            digest.update(&bytes);
            if let Some(size) = size {
                remaining -= size;
                if size <= ROW_BYTES {
                    rows.push(row);
                } else {
                    let mut stub = identity(&row);
                    stub["detail_pointer"] = json!(format!("/details/{}", details.len()));
                    details.push(row);
                    rows.push(stub);
                }
            } else {
                // Even a single argument or work graph can exceed a page.
                // Keep its exact JSON byte-addressable outside the row index.
                let mut stub = identity(&row);
                let canonical = CanonicalToolResult::text(String::from_utf8(bytes).expect("JSON is UTF-8"));
                let length = canonical.exact_bytes;
                stub["detail_sha256"] = json!(canonical.sha256);
                if let Some(id) = retain(session, origin, canonical).await {
                    stub["detail_recovery"] = byte_recovery_recipe(id, length);
                } else {
                    stub["detail_gap"] = true.into();
                    page_detail_gaps += 1;
                }
                rows.push(stub);
                break;
            }
        }
        rows.reverse();
        let mut page = json!({ "next": next });
        page["rows"] = Value::Array(rows);
        page["details"] = Value::Array(details);
        let canonical = CanonicalToolResult::json_bytes(&page);
        let sha256 = canonical.sha256.clone();
        let bytes = canonical.exact_bytes;
        if let Some(id) = retain(session, origin, canonical).await {
            let start = pending.len();
            retained += end - start;
            detail_gaps += page_detail_gaps;
            next = json!({
                "start": start, "end": end, "canonical_bytes": bytes, "canonical_sha256": sha256,
                "recovery": recovery_recipe(id, [
                    json!({"kind":"json_pointer","pointer":"/next"}),
                    json!({"kind":"structured","format":"json","pointer":"/rows","max_rows":16}),
                ]),
            });
        }
    }
    json!({
        "total":total, "retained_rows":retained, "gap_rows":total - retained,
        "detail_gaps":detail_gaps, "first":next,
        "population_sha256":hex::encode(digest.finalize()),
    })
}

#[expect(clippy::expect_used, reason = "The caller builds the inventory as an object")]
pub(super) async fn freeze(
    session: &Arc<Session>,
    origin: &str,
    mut inventory: Value,
) -> Result<String, String> {
    let mut pages = json!({});
    let mut complete = true;
    let fields = inventory.as_object_mut().expect("inventory envelope");
    fields.remove("outstanding");
    for name in GROUPS {
        let rows = match fields.remove(name) {
            Some(Value::Array(rows)) => rows,
            Some(graph) => vec![graph],
            None => continue,
        };
        let group = freeze_group(session, origin, rows).await;
        complete &= group["gap_rows"] == 0 && group["detail_gaps"] == 0;
        pages[name] = group;
    }
    let mut summary = inventory.clone();
    // Explicit selectors such as /call_arguments also reach a page link,
    // never a fabricated empty array when the normal snapshot overflowed.
    for name in GROUPS {
        if let Some(group) = pages.get(name) {
            inventory[name] = json!({"paged":true, "page_group":group});
        }
    }
    summary["kind"] = "resume_state_summary".into();
    summary["pages"] = pages;
    summary["retention_complete"] = complete.into();
    summary["recovery"] = PAGE_RECOVERY.into();
    inventory["outstanding"] = summary;
    serde_json::to_string(&inventory).map_err(|error| error.to_string())
}
