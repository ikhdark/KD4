//! Owns the artifact references a compaction summary keeps.

use codex_tool_artifacts::ArtifactAccess;
use codex_tool_artifacts::HistoricalAuthenticity;

use crate::session::*;
use crate::session::tool_artifacts::recorded_identity_match;
use crate::tool_history::ARTIFACT_DIRECTORY_SOURCE;

const ARTIFACT_IDENTITY_MISMATCH: &str =
    "Do not use this handle as the recorded artifact. Preserve both identities and original selectors; use already delivered evidence or resolve the mismatch with the storage owner. Do not replay the producer.";
const PINS_IN_DIRECTORY: &str =
    "Recover omitted pins with read_tool_output({artifact_id:directory.artifact_id, selectors:[directory.selector]}), following its continuations. Directory entries are references, not the content they name.";

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum IdentityMatch {
    Mismatched,
    Unknown,
    Unverified,
    Matched,
}

impl Session {
    async fn check_compaction_artifact_pin(
        &self,
        pin: &mut serde_json::Value,
        checks: &mut BTreeMap<String, serde_json::Value>,
        descendants: &mut Option<Vec<codex_protocol::ThreadId>>,
    ) {
        let Some(id) = pin["artifact_id"].as_str() else { return };
        let id = id.to_string();
        let mut check = if let Some(check) = checks.get(&id) {
            check.clone()
        } else {
            let check = self.audit_history_artifact(
                self.codex_home().await.as_path(), &id,
                crate::tools::handlers::read_tool_output_spec::READ_TOOL_OUTPUT_MAX_BYTES,
                descendants,
            ).await;
            checks.insert(id, check.clone());
            check
        };
        let expected_bytes = pin["bytes"].as_u64();
        let expected_hash = pin["sha256"].as_str();
        let comparison = recorded_identity_match(&check, expected_bytes, expected_hash);
        // A readable handle missing a required field remains unusable even
        // though we cannot conclude that its contents differ.
        let observed = &check["identity"];
        let incomplete = check["access"] == ArtifactAccess::Readable.as_str()
            && ((expected_bytes.is_some() && !observed["canonical_bytes"].is_u64())
                || (expected_hash.is_some() && !observed["canonical_sha256"].is_string()));
        let identity_match = if comparison == Some(false) || incomplete {
            let mismatch = comparison == Some(false);
            check["reason"] = if mismatch {
                "recorded_identity_mismatch"
            } else {
                "recorded_identity_unavailable"
            }.into();
            check["recovery"] = serde_json::json!({
                "instruction": ARTIFACT_IDENTITY_MISMATCH,
            });
            if mismatch { IdentityMatch::Mismatched } else { IdentityMatch::Unknown }
        } else if comparison.is_none() {
            IdentityMatch::Unknown
        } else if observed["historical_authenticity"] != HistoricalAuthenticity::Authenticated.as_str() {
            IdentityMatch::Unverified
        } else {
            IdentityMatch::Matched
        };
        check["identity_match"] = serde_json::json!(identity_match);
        pin["reference_check"] = check;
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
        if let Some(pins) = payload["artifacts"].as_array_mut() {
            for pin in pins {
                self.check_compaction_artifact_pin(pin, &mut checks, &mut descendants)
                    .await;
            }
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
                for pin in pins {
                    self.check_compaction_artifact_pin(pin, &mut checks, &mut descendants)
                        .await;
                }
            }
            payload["directory"] = self.retain_context_source(ARTIFACT_DIRECTORY_SOURCE, pins).await?;
            payload["instruction"] = format!("{} {PINS_IN_DIRECTORY}", payload["instruction"].as_str().unwrap_or_default()).into();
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
        Ok(Some(payload.to_string()))
    }
}
