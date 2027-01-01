//! Owns the artifact references a compaction summary keeps.

use codex_tool_artifacts::ArtifactAccess;
use codex_tool_artifacts::ArtifactAccessReason;
use codex_tool_artifacts::HistoricalAuthenticity;

use crate::session::*;
use crate::session::tool_artifacts::recorded_identity_match;
use crate::tool_history::ARTIFACT_DIRECTORY_SOURCE;

/// What the checks leave of the references.
#[derive(Clone, Copy)]
enum Reference {
    Matched,
    /// Readable, but nothing confirms that it is the recorded one.
    Unverified,
    /// Another content than the recorded one, or nothing that this thread could read.
    Unusable,
}

/// The size and hash that were recorded for a reference, and not what its handle names now.
struct RecordedIdentity {
    bytes: Option<u64>,
    sha256: Option<String>,
}

fn judge(check: &serde_json::Value, recorded: &RecordedIdentity) -> Reference {
    if check["access"] != ArtifactAccess::Readable.as_str() {
        // read_tool_output goes to a worker's or the caller's own artifact by itself.
        let routed = check["reason"] == ArtifactAccessReason::DifferentOwner.as_str()
            && check["recovery"]["arguments"].is_object();
        let is_writing = check["access"] == ArtifactAccess::Writing.as_str();
        // A file that is locked now can be read later.
        let is_passing = check["reason"] == ArtifactAccessReason::StorageError.as_str();
        return if routed || is_writing || is_passing { Reference::Unverified } else { Reference::Unusable };
    }
    let observed = &check["identity"];
    let comparison = recorded_identity_match(check, recorded.bytes, recorded.sha256.as_deref());
    // Without a field that was recorded, a difference can stay unnoticed.
    let incomplete = (recorded.bytes.is_some() && !observed["canonical_bytes"].is_u64())
        || (recorded.sha256.is_some() && !observed["canonical_sha256"].is_string());
    match comparison {
        Some(false) => Reference::Unusable,
        _ if incomplete => Reference::Unusable,
        Some(true) if observed["historical_authenticity"] == HistoricalAuthenticity::Authenticated.as_str() => {
            Reference::Matched
        }
        _ => Reference::Unverified,
    }
}

impl Session {
    /// Keeps the references that can still be read and returns how many it took out.
    async fn keep_usable_pins(
        &self,
        state: &crate::tool_history::ToolHistoryState,
        pins: &mut Vec<serde_json::Value>,
        checks: &mut BTreeMap<String, serde_json::Value>,
        descendants: &mut Option<Vec<codex_protocol::ThreadId>>,
    ) -> u64 {
        let mut usable = Vec::with_capacity(pins.len());
        let mut unusable = 0;
        for mut pin in std::mem::take(pins) {
            let Some(id) = pin["artifact_id"].as_str().map(str::to_string) else { continue };
            if !checks.contains_key(&id) {
                let check = self.audit_history_artifact(
                    self.codex_home().await.as_path(), &id,
                    crate::tools::handlers::read_tool_output_spec::READ_TOOL_OUTPUT_MAX_BYTES,
                    descendants,
                ).await;
                checks.insert(id.clone(), check);
            }
            let ledger = state.artifact_identity(&id);
            let recorded = RecordedIdentity {
                bytes: pin["bytes"].as_u64().or(ledger.map(|(bytes, _)| bytes)),
                sha256: pin["sha256"].as_str().or(ledger.map(|(_, sha256)| sha256)).map(str::to_string),
            };
            match judge(&checks[&id], &recorded) {
                Reference::Matched => {}
                Reference::Unverified => pin["unverified"] = true.into(),
                Reference::Unusable => {
                    unusable += 1;
                    continue;
                }
            }
            usable.push(pin);
        }
        *pins = usable;
        unusable
    }

    pub(crate) async fn compaction_artifact_pins(
        &self,
        state: &crate::tool_history::ToolHistoryState,
        items: &[ResponseItem],
    ) -> CodexResult<Option<String>> {
        let Some(prepared) = state.prepare_artifact_pin_payload_for_items(items) else {
            return Ok(None);
        };
        let mut payload = prepared.payload;
        let mut rendered_candidates = prepared.rendered_candidates;
        let mut checks = BTreeMap::new();
        let mut descendants = None;
        let mut unusable = 0;
        if let Some(pins) = payload["artifacts"].as_array_mut() {
            unusable = self.keep_usable_pins(state, pins, &mut checks, &mut descendants).await;
        }
        if payload["omitted_artifact_count"].as_u64().unwrap_or(0) != 0
            || payload["omitted_detail_count"].as_u64().unwrap_or(0) != 0
            || codex_utils_string::approx_token_count(&payload.to_string())
                > crate::tool_history::COMPACTION_ARTIFACT_PIN_TOKEN_BUDGET
        {
            let retained = state.for_artifact_directory(items);
            let mut pins = retained.artifact_recovery_directory_reusing(&mut rendered_candidates);
            drop(rendered_candidates);
            if let Some(pins) = pins.as_array_mut() {
                pins.extend(prepared.additional_references);
                unusable = self.keep_usable_pins(state, pins, &mut checks, &mut descendants).await;
            }
            // The ledger keeps what this lists as long as the history names the directory.
            let directory = self.retain_context_source(ARTIFACT_DIRECTORY_SOURCE, pins).await?;
            payload["directory"] = serde_json::json!({
                "artifact_id": directory["artifact_id"], "selectors": [directory["selector"]],
            });
            while codex_utils_string::approx_token_count(&payload.to_string())
                > crate::tool_history::COMPACTION_ARTIFACT_PIN_TOKEN_BUDGET
            {
                if payload["artifacts"]
                    .as_array_mut()
                    .and_then(Vec::pop)
                    .is_none()
                {
                    break;
                }
                payload["omitted_artifact_count"] =
                    (payload["omitted_artifact_count"].as_u64().unwrap_or(0) + 1).into();
            }
        }
        if let Some(fields) = payload.as_object_mut() {
            fields.retain(|key, value| !(key.starts_with("omitted_") && *value == 0));
            if unusable > 0 {
                fields.insert("no_longer_readable_count".into(), unusable.into());
            }
        }
        Ok(Some(payload.to_string()))
    }
}
