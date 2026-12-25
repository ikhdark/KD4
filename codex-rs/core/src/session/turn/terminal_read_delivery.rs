//! A tool-disabled answer cannot follow a native read's continuation. Fill
//! ordinary exact clipped selections and restore compacted exact read results
//! from their authenticated archives. The original receipt, cap, and rollout
//! are unchanged; the prepared prompt still has to pass full-window admission.

use std::sync::Arc;
use std::sync::Mutex;

use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::ResponseInputItem;
use codex_tool_artifacts::HistoricalAuthenticity;
use codex_tool_artifacts::ReadToolOutputError;
use codex_tool_artifacts::ReadToolOutputResult;
use codex_tool_artifacts::SelectionStatus;
use codex_tool_artifacts::ToolOutputSelector;
use codex_tool_artifacts::ToolOutputSelectorResult;
use codex_tool_artifacts::ToolOutputSelectorStatus;
use codex_tool_artifacts::ToolOutputSnapshot;
use codex_tool_artifacts::load_tool_output_snapshot;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;

use super::Prompt;
use super::Session;
use super::TurnContext;
use super::prepared_prompt::project_provider_read_outputs;
use super::prepared_prompt::provider_read_indexes;
use crate::tools::handlers::read_tool_output_spec::READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES;
use crate::compact::UNREAD_TOOL_OUTPUT_KIND;

const EVIDENCE_WITH_ANOTHER_OWNER: &str =
    "Recover the original evidence through its owning thread, or provide another authoritative source.";
const EVIDENCE_WRITER_ACTIVE: &str =
    "Wait for the existing writer to settle, then recover the original evidence.";
const EVIDENCE_ACCESS_FAILED: &str =
    "Resolve the artifact access or I/O failure with its owner, then recover the original evidence.";
const EVIDENCE_TOO_LARGE: &str =
    "Recover the exact evidence in bounded selections before requesting a tool-disabled answer.";
const EVIDENCE_REFUSED: &str =
    "Do not use the refused evidence; recover it from a verified owner or another authoritative source.";
const EXACT_SELECTION_INCLUDED: &str =
    "Exact selected bytes were included from the retained snapshot for this tool-disabled request. The original bounded read receipt is unchanged.";

#[derive(Default)]
pub(crate) struct TerminalReadDelivery {
    clipped: Mutex<Vec<Arc<ClippedRead>>>,
    exact: Mutex<Vec<(String, [u8; 32])>>,
}

struct ClippedRead {
    call_id: String,
    original: String,
}

#[derive(Clone, Copy)]
enum RecoveryCause {
    InvalidReceipt,
    MissingSnapshot,
    SnapshotStillWriting,
    UnreadableSnapshot,
    UnauthenticatedSnapshot,
    IncompleteSnapshot,
    IdentityMismatch,
    InvalidSelection,
    DeliveryBudgetExceeded,
}

impl RecoveryCause {
    fn code(self) -> &'static str {
        match self {
            Self::InvalidReceipt => "invalid_receipt",
            Self::MissingSnapshot => "missing_snapshot",
            Self::SnapshotStillWriting => "snapshot_still_writing",
            Self::UnreadableSnapshot => "unreadable_snapshot",
            Self::UnauthenticatedSnapshot => "unauthenticated_snapshot",
            Self::IncompleteSnapshot => "incomplete_snapshot",
            Self::IdentityMismatch => "identity_mismatch",
            Self::InvalidSelection => "invalid_selection",
            Self::DeliveryBudgetExceeded => "delivery_budget_exceeded",
        }
    }

    fn next_action(self) -> &'static str {
        match self {
            Self::MissingSnapshot =>
                EVIDENCE_WITH_ANOTHER_OWNER,
            Self::SnapshotStillWriting =>
                EVIDENCE_WRITER_ACTIVE,
            Self::UnreadableSnapshot =>
                EVIDENCE_ACCESS_FAILED,
            Self::DeliveryBudgetExceeded =>
                EVIDENCE_TOO_LARGE,
            _ =>
                EVIDENCE_REFUSED,
        }
    }
}

struct RecoverySource<'a> {
    owner: &'a str,
    call_id: &'a str,
    artifact_id: Option<&'a str>,
    canonical_sha256: Option<&'a str>,
    canonical_bytes: Option<u64>,
}

impl RecoverySource<'_> {
    fn failure(&self, cause: RecoveryCause, detail: impl std::fmt::Display) -> RecoveryFailure {
        RecoveryFailure {
            cause,
            message: format!(
                "Terminal read recovery refused [{}] (owner={}, call={}, artifact={}, expected_sha256={}, expected_bytes={}): {}. {} Recovery did not replay the producer.",
                cause.code(),
                self.owner,
                self.call_id,
                self.artifact_id.unwrap_or("unknown"),
                self.canonical_sha256.unwrap_or("unknown"),
                self.canonical_bytes.map_or_else(|| "unknown".to_owned(), |bytes| bytes.to_string()),
                detail,
                cause.next_action(),
            ),
        }
    }

    fn snapshot_failure(&self, error: ReadToolOutputError) -> RecoveryFailure {
        let (cause, detail) = match error {
            ReadToolOutputError::Expired => (
                RecoveryCause::MissingSnapshot,
                "snapshot is not retained in this thread".to_owned(),
            ),
            ReadToolOutputError::OwnedByOtherThread { owner_thread_id, .. } => (
                RecoveryCause::MissingSnapshot,
                format!("snapshot belongs to thread {owner_thread_id}, not the expected owner"),
            ),
            ReadToolOutputError::StillWriting => (
                RecoveryCause::SnapshotStillWriting,
                "snapshot capture is not settled".to_owned(),
            ),
            ReadToolOutputError::Io(detail) => (RecoveryCause::UnreadableSnapshot, detail),
            ReadToolOutputError::Corrupt(detail) => (RecoveryCause::UnauthenticatedSnapshot, detail),
            ReadToolOutputError::InvalidArtifactId => (
                RecoveryCause::InvalidReceipt,
                "artifact ID is not a canonical UUID".to_owned(),
            ),
            ReadToolOutputError::InvalidRange(detail) => (RecoveryCause::InvalidSelection, detail),
        };
        self.failure(cause, detail)
    }

    fn reserve(&self, remaining: &mut u64, bytes: u64) -> Result<(), RecoveryFailure> {
        *remaining = remaining.checked_sub(bytes).ok_or_else(|| {
            self.failure(
                RecoveryCause::DeliveryBudgetExceeded,
                format!("requires {bytes} source bytes with {remaining} left in the terminal read delivery limit"),
            )
        })?;
        Ok(())
    }

    async fn authenticated_snapshot(
        &self,
        turn: &TurnContext,
        artifact: &str,
        unauthenticated: &'static str,
    ) -> Result<Arc<ToolOutputSnapshot>, RecoveryFailure> {
        let snapshot = load_tool_output_snapshot(&turn.config.codex_home, self.owner, artifact)
            .await
            .map_err(|error| self.snapshot_failure(error))?;
        if snapshot.authenticity() != HistoricalAuthenticity::Authenticated {
            return Err(self.failure(RecoveryCause::UnauthenticatedSnapshot, unauthenticated));
        }
        Ok(snapshot)
    }

    fn verify_snapshot_identity(&self, result: &ReadToolOutputResult) -> Result<(), RecoveryFailure> {
        if self.artifact_id != Some(result.artifact_id.as_str())
            || self.canonical_bytes != Some(result.canonical_bytes)
            || self.canonical_sha256 != Some(result.canonical_sha256.as_str())
        {
            return Err(self.failure(
                RecoveryCause::IdentityMismatch,
                format!(
                    "observed artifact={}, sha256={}, bytes={}",
                    result.artifact_id, result.canonical_sha256, result.canonical_bytes,
                ),
            ));
        }
        if !result.capture_complete {
            return Err(self.failure(
                RecoveryCause::IncompleteSnapshot,
                "snapshot did not capture the entire original output",
            ));
        }
        Ok(())
    }

    fn verify_selection<'a>(
        &self,
        result: &'a ReadToolOutputResult,
    ) -> Result<&'a ToolOutputSelectorResult, RecoveryFailure> {
        let [row] = result.results.as_slice() else {
            return Err(self.failure(
                RecoveryCause::InvalidSelection,
                "expected one exact selection",
            ));
        };
        if !result.complete || !row.complete || row.status != ToolOutputSelectorStatus::Ok {
            let cause = match row.status {
                ToolOutputSelectorStatus::SelectorTooLarge
                | ToolOutputSelectorStatus::AggregateOmitted => RecoveryCause::DeliveryBudgetExceeded,
                _ => RecoveryCause::InvalidSelection,
            };
            return Err(self.failure(
                cause,
                format_args!("exact selection was not delivered ({:?})", row.status),
            ));
        }
        Ok(row)
    }
}

pub(super) struct RecoveryFailure {
    cause: RecoveryCause,
    pub(super) message: String,
}

impl RecoveryFailure {
    pub(super) fn code(&self) -> &'static str {
        self.cause.code()
    }
}

fn range(row: &Value) -> Option<(u64, u64)> {
    Some((
        row["canonical_range"]["start"].as_u64()?,
        row["canonical_range"]["end"].as_u64()?,
    ))
}

fn is_oversized(row: &Value) -> bool {
    ToolOutputSelectorResult::row_status(row) == Some(ToolOutputSelectorStatus::SelectorTooLarge)
}

pub(crate) fn is_clipped_selection(packet: &Value) -> bool {
    let Some(bytes) = packet["canonical_bytes"].as_u64() else {
        return false;
    };
    let Some(rows) = packet["results"].as_array() else {
        return false;
    };
    let Some(id) = packet["artifact_id"].as_str() else {
        return false;
    };
    packet["complete"] == false
        && packet["retained_artifact_complete"] == true
        && packet["retained_bytes"] == bytes
        && packet["source_sha256"].is_string()
        && packet["recovery"]["tool"] == crate::tools::command_output_artifact::READ_TOOL_OUTPUT_TOOL_NAME
        && packet["recovery"]["arguments"]["artifact_id"] == id
        && packet["recovery"]["snapshot"]["canonical_sha256"] == packet["source_sha256"]
        && packet["recovery"]["snapshot"]["canonical_bytes"] == bytes
        && [
            "continuation",
            "page_selectors",
            "delivery_note",
            "selector_errors",
            "selector_bindings",
            "selector_errors_omitted",
            "selector_bindings_omitted",
            "snapshot_error",
            "inspection_proof_error",
        ]
        .iter()
        .all(|key| packet.get(*key).is_none())
        && rows.len() <= 64
        && rows.iter().any(is_oversized)
        && rows.iter().all(|row| {
            matches!(row["selector"]["kind"].as_str(), Some("bytes" | "lines"))
                && range(row).is_some_and(|(start, end)| {
                    start < end
                        && end <= bytes
                        && match ToolOutputSelectorResult::row_status(row) {
                            Some(ToolOutputSelectorStatus::SelectorTooLarge) => {
                                row["complete"] == false && row.get("text").is_none()
                            }
                            Some(ToolOutputSelectorStatus::Ok) => {
                                row["complete"] == true
                                    && row["text"]
                                        .as_str()
                                        .is_some_and(|s| s.len() as u64 == end - start)
                            }
                            _ => false,
                        }
                })
        })
}

impl TerminalReadDelivery {
    // Keep identity, not a second copy of an already delivered result. It may
    // outlive the offer when compaction archives a previously inline sibling.
    pub(crate) fn remember_exact(&self, call_id: &str, digest: [u8; 32]) {
        self.exact
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((call_id.to_owned(), digest));
    }

    // The registry calls this only for ordinary provider-visible reads whose
    // hooks and workspace checks retained the producer's original receipt.
    pub(crate) fn stage(&self, response: &ResponseInputItem) {
        let ResponseInputItem::FunctionCallOutput { call_id, output } = response else {
            return;
        };
        let FunctionCallOutputBody::Text(original) = &output.body else {
            return;
        };
        if !serde_json::from_str::<Value>(original)
            .is_ok_and(|packet| is_clipped_selection(&packet))
        {
            return;
        }
        self.clipped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Arc::new(ClippedRead {
                call_id: call_id.clone(),
                original: original.clone(),
            }));
    }
}

pub(super) async fn project(
    sess: &Session,
    turn: &TurnContext,
    prompt: &Prompt,
) -> Result<Option<Prompt>, RecoveryFailure> {
    let Some(delivery) = turn.extension_data.get::<TerminalReadDelivery>() else {
        return Ok(None);
    };
    let entries = delivery
        .clipped
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let indexes = provider_read_indexes(prompt);
    let mut remaining = READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES as u64;
    let mut hydrated = Vec::new();
    let thread_id = sess.thread_id().to_string();
    for entry in &entries {
        if !indexes.iter().any(|index| {
            index.get(entry.call_id.as_str()).copied().flatten()
                .is_some_and(|(_, text)| text == entry.original)
        }) {
            continue;
        }
        // All variants refer to the same authenticated snapshot. Load it
        // once, then substitute only the exact matching original receipts.
        let mut packet: Map<String, Value> = serde_json::from_str(&entry.original).map_err(|_| {
            RecoverySource {
                owner: &thread_id,
                call_id: &entry.call_id,
                artifact_id: None,
                canonical_sha256: None,
                canonical_bytes: None,
            }
            .failure(
                RecoveryCause::InvalidReceipt,
                "clipped read receipt is not a valid JSON object",
            )
        })?;
        let source = RecoverySource {
            owner: &thread_id,
            call_id: &entry.call_id,
            artifact_id: packet.get("artifact_id").and_then(Value::as_str),
            canonical_sha256: packet.get("source_sha256").and_then(Value::as_str),
            canonical_bytes: packet.get("canonical_bytes").and_then(Value::as_u64),
        };
        let invalid_receipt = |detail| source.failure(RecoveryCause::InvalidReceipt, detail);
        let artifact = source
            .artifact_id
            .ok_or_else(|| invalid_receipt("missing artifact ID"))?;
        let bytes = source
            .canonical_bytes
            .ok_or_else(|| invalid_receipt("missing canonical byte count"))?;
        if source.canonical_sha256.is_none() {
            return Err(invalid_receipt("missing canonical digest"));
        }
        let rows = packet
            .get("results")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid_receipt("missing results"))?;
        let needed = rows
            .iter()
            .filter(|row| is_oversized(row))
            .try_fold(0_u64, |total, row| {
                let (start, end) = range(row)?;
                total.checked_add(end.checked_sub(start)?)
            })
            .ok_or_else(|| invalid_receipt("invalid clipped selector ranges"))?;
        source.reserve(&mut remaining, needed)?;
        let snapshot = source
            .authenticated_snapshot(turn, artifact, "snapshot is not authenticated")
            .await?;
        let mut rows = rows.clone();
        let mut ranges = Vec::with_capacity(rows.len());
        for row in &mut rows {
            let (start, end) =
                range(row).ok_or_else(|| invalid_receipt("missing selector range"))?;
            ranges.push((start, end));
            if !is_oversized(row) {
                continue;
            }
            let selected = snapshot
                .select_within_source_bytes(
                    vec![ToolOutputSelector::Bytes { start, end }],
                    READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES,
                    (end - start) as usize,
                )
                .await
                .map_err(|error| source.snapshot_failure(error))?;
            source.verify_snapshot_identity(&selected)?;
            let selected_row = source.verify_selection(&selected)?;
            if !selected_row
                .canonical_range
                .as_ref()
                .is_some_and(|r| (r.start, r.end) == (start, end))
            {
                return Err(source.failure(
                    RecoveryCause::IdentityMismatch,
                    format_args!(
                        "expected selection {start}..{end}, observed {:?}",
                        selected_row.canonical_range,
                    ),
                ));
            }
            let text = selected_row
                .text
                .as_ref()
                .filter(|text| text.len() as u64 == end - start)
                .ok_or_else(|| {
                    source.failure(
                        RecoveryCause::InvalidSelection,
                        "missing exact selection text or byte count mismatch",
                    )
                })?;
            let fields = row
                .as_object_mut()
                .ok_or_else(|| invalid_receipt("non-object result row"))?;
            for key in [
                "continuation",
                "child_selectors",
                "subdivision_plan",
                "message",
            ] {
                fields.remove(key);
            }
            row["status"] = json!(ToolOutputSelectorStatus::Ok);
            row["complete"] = json!(true);
            row["exact_bytes"] = json!(end - start);
            row["text"] = json!(text);
        }
        ranges.sort_unstable();
        let covered = ranges.into_iter().try_fold(0_u64, |end, (start, next)| {
            (start <= end).then_some(end.max(next))
        });
        packet.insert("results".into(), json!(rows));
        packet.insert("complete".into(), json!(true));
        packet.insert("delivered_selection_complete".into(), json!(true));
        packet.insert("selection_status".into(), json!(SelectionStatus::Complete));
        packet.insert("file_complete".into(), json!(covered == Some(bytes)));
        packet.insert(
            "delivery_note".into(),
            json!(
                EXACT_SELECTION_INCLUDED
            ),
        );
        packet.remove("recovery");
        hydrated.push((
            entry.call_id.as_str(),
            entry.original.as_str(),
            Value::Object(packet).to_string(),
        ));
    }
    let exact = delivery
        .exact
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    for (call_id, digest) in &exact {
        for (i, index) in indexes.iter().enumerate() {
            if indexes[..i].iter().any(|prior| Arc::ptr_eq(prior, index)) {
                continue;
            }
            let Some((_, original)) = index.get(call_id.as_str()).copied().flatten() else {
                continue;
            };
            // A full read is already usable. Only inspect the compaction
            // owner's typed locator, not arbitrary tool output or plan pins.
            if !original.contains(UNREAD_TOOL_OUTPUT_KIND)
                || hydrated
                    .iter()
                    .any(|(id, body, _)| *id == call_id.as_str() && *body == original)
            {
                continue;
            }
            let Ok(pin) = serde_json::from_str::<Value>(original) else {
                continue;
            };
            if pin["kind"] != UNREAD_TOOL_OUTPUT_KIND {
                continue;
            }
            let full = recover_compacted_read(
                turn,
                &thread_id,
                call_id,
                digest,
                &pin["recovery"],
                &mut remaining,
            )
            .await?;
            hydrated.push((call_id.as_str(), original, full));
        }
    }
    let replacements = hydrated
        .iter()
        .map(|&(id, body, ref full)| (id, body, full.as_str()))
        .collect::<Vec<_>>();
    Ok((!replacements.is_empty()).then(|| project_provider_read_outputs(prompt, &indexes, &replacements)))
}

async fn recover_compacted_read(
    turn: &TurnContext,
    thread_id: &str,
    call_id: &str,
    digest: &[u8; 32],
    recovery: &Value,
    remaining: &mut u64,
) -> Result<String, RecoveryFailure> {
    let source = RecoverySource {
        owner: thread_id,
        call_id,
        artifact_id: recovery["artifact_id"].as_str(),
        canonical_sha256: recovery["canonical_sha256"].as_str(),
        canonical_bytes: recovery["canonical_bytes"].as_u64(),
    };
    let invalid_locator = |detail| source.failure(RecoveryCause::InvalidReceipt, detail);
    let artifact = source
        .artifact_id
        .ok_or_else(|| invalid_locator("missing compaction artifact ID"))?;
    let bytes = source
        .canonical_bytes
        .ok_or_else(|| invalid_locator("missing compaction byte count"))?;
    if source.canonical_sha256.is_none()
        || recovery["kind"] != "local_compaction_text_recovery"
        || recovery["complete"] != true
    {
        return Err(invalid_locator("incomplete or incompatible compaction locator"));
    }
    source.reserve(remaining, bytes)?;
    let snapshot = source
        .authenticated_snapshot(turn, artifact, "compaction snapshot is not authenticated")
        .await?;
    let result = snapshot
        .select_within_source_bytes(
            vec![ToolOutputSelector::JsonPointer {
                pointer: "/items/0".to_owned(),
            }],
            READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES,
            bytes as usize,
        )
        .await
        .map_err(|error| source.snapshot_failure(error))?;
    source.verify_snapshot_identity(&result)?;
    let row = source.verify_selection(&result)?;
    let item = row.value.as_ref().ok_or_else(|| {
        source.failure(RecoveryCause::InvalidSelection, "compaction selection has no output item")
    })?;
    let body = item["output"].as_str().ok_or_else(|| {
        source.failure(RecoveryCause::InvalidSelection, "compacted item has no exact output text")
    })?;
    let observed: [u8; 32] = Sha256::digest(body.as_bytes()).into();
    if item["type"] != "function_call_output" || item["call_id"] != call_id || &observed != digest {
        return Err(source.failure(
            RecoveryCause::IdentityMismatch,
            format!(
                "expected function_call_output with body sha256={}; observed type={:?}, call={:?}, body sha256={}",
                hex::encode(digest), item["type"].as_str(), item["call_id"].as_str(), hex::encode(observed),
            ),
        ));
    }
    Ok(body.to_owned())
}
