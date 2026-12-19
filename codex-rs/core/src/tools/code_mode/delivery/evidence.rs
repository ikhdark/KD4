use codex_code_mode::CellId;
use codex_tools::ToolName;
use serde_json::Value as JsonValue;
use sha2::Digest;
use sha2::Sha256;

use super::super::CodeModeService;
use super::super::delivery_recovery::DeliveryArtifactCoverage;
use super::super::delivery_recovery::delivery_recovery_refusal;
use super::super::delivery_recovery::recoverable_command_log_byte_omissions;

impl CodeModeService {
    pub(in crate::tools::code_mode) fn record_delivery_evidence(
        &self,
        cell_id: &CellId,
        tool_name: &ToolName,
        (artifact_required, artifact): (bool, Option<(String, String, u64)>),
        signal: Option<&JsonValue>,
        value: &JsonValue,
        recovery_only: bool,
    ) -> Option<JsonValue> {
        // Parse and hash before taking the admission guard: a result can be
        // several MiB, and every packet transition in the session waits on it.
        let exact = match (artifact_required, artifact.as_ref()) {
            (true, Some((_, sha256, _))) => {
                let text = value.as_str().or_else(|| value["output"].as_str());
                text.is_some_and(|text| hex::encode(Sha256::digest(text.as_bytes())) == *sha256)
                    || {
                        let parsed =
                            text.and_then(|text| serde_json::from_str::<JsonValue>(text).ok());
                        codex_tools::CanonicalToolResult::json(
                            parsed.as_ref().unwrap_or(value).clone(),
                        )
                        .sha256
                            == *sha256
                    }
            }
            _ => false,
        };
        let mut admission = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let metrics = admission.metrics_mut(cell_id.as_str())?;
        // An originating producer obligation is explicitly full coverage.
        // Only the bounded selector branch below records selector-scoped debt.
        let originating_artifact_id = if artifact_required && !recovery_only {
            if let Some((id, sha256, bytes)) = artifact {
                let coverage = metrics
                    .delivery_recovery
                    .entry(id.clone())
                    .or_insert_with(|| DeliveryArtifactCoverage {
                        sha256: sha256.clone(),
                        bytes,
                        ranges: Vec::new(),
                        required_ranges: Vec::new(),
                    });
                if coverage.sha256 == sha256 && coverage.bytes == bytes {
                    coverage.required_ranges.clear();
                    if exact {
                        coverage.cover([(0, bytes)]);
                    }
                    Some(id)
                } else {
                    metrics.delivery_blocked = true;
                    None
                }
            } else {
                // Without authenticated identity, a later arbitrary read cannot
                // prove this missing canonical output was recovered.
                metrics.delivery_blocked = true;
                None
            }
        } else {
            None
        };
        if !recovery_only && value["complete"] == false
            && let (Some(id), Some(sha256), Some(bytes), Some(results)) = (
                value["artifact_id"].as_str(),
                value["canonical_sha256"].as_str(),
                value["canonical_bytes"].as_u64(),
                value["results"].as_array(),
            )
        {
            let range = |result: &JsonValue| {
                let start = result["canonical_range"]["start"].as_u64()?;
                let end = result["canonical_range"]["end"].as_u64()?;
                (start <= end && end <= bytes).then_some((start, end))
            };
            // A selector error makes the whole read incomplete without hiding
            // the selections that were delivered. Only unfinished results owe
            // recovery; finished ones already delivered their exact ranges.
            let omissions = (tool_name == &ToolName::plain("read_tool_output"))
                .then(|| recoverable_command_log_byte_omissions(value))
                .flatten();
            let omission_bounds_known = omissions.is_some();
            let mut required_ranges = omissions.unwrap_or_default();
            let mut delivered_ranges = Vec::new();
            let mut unauthenticated = false;
            for result in results {
                match (result["complete"] == true, range(result)) {
                    (true, delivered) => delivered_ranges.extend(delivered),
                    (false, Some((start, end)))
                        if tool_name == &ToolName::plain("read_tool_output")
                            && value["historical_authenticity"] == "unverified"
                            && value["retained_artifact_complete"] == true
                            && result["status"] == "ok"
                            && result["selector"]["kind"] == "bytes"
                            && result["selector"]["start"].as_u64() == Some(start)
                            && result["continuation"]["kind"] == "bytes"
                            && result["continuation"]["start"].as_u64() == Some(end)
                            && result["exact_bytes"].as_u64() == Some(end - start)
                            && (result["text"].is_string() || result["data_base64"].is_string())
                            && let Some(limit) = result["selector"]["end"].as_u64()
                            && end < limit && limit <= bytes
                            && result["continuation"]["end"].as_u64() == Some(limit) =>
                    {
                        // A native command-log page names the delivered prefix,
                        // not the debt, in canonical_range. Owe the full window
                        // and credit only the prefix present in this receipt.
                        required_ranges.push((start, limit));
                        delivered_ranges.push((start, end));
                    }
                    (false, Some(required)) => required_ranges.push(required),
                    (false, None)
                        if omission_bounds_known && result["status"] == "aggregate_omitted" => {
                        // The native continuation named the whole omitted window above.
                    }
                    (false, None) => unauthenticated = true,
                }
            }
            if unauthenticated {
                // A cursor without authenticated ranges is not proof of exact
                // coverage. Do not make an incomplete search deliverable.
                metrics.delivery_blocked = true;
            } else if !required_ranges.is_empty() {
                let coverage = match metrics.delivery_recovery.entry(id.to_string()) {
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let mut coverage = DeliveryArtifactCoverage {
                            sha256: sha256.to_string(),
                            bytes,
                            ..Default::default()
                        };
                        coverage.add_required_ranges(required_ranges);
                        entry.insert(coverage)
                    }
                    std::collections::hash_map::Entry::Occupied(entry) => {
                        let coverage = entry.into_mut();
                        if coverage.sha256 != sha256 || coverage.bytes != bytes {
                            // Never merge selections from inconsistent coordinate spaces.
                            metrics.delivery_blocked = true;
                        } else if !coverage.required_ranges.is_empty() {
                            coverage.add_required_ranges(required_ranges);
                        }
                        coverage
                    }
                };
                if coverage.sha256 == sha256 && coverage.bytes == bytes {
                    coverage.cover(delivered_ranges);
                }
            }
        }
        if let Some(evidence) = signal.and_then(|signal| signal.get("semantic_evidence"))
            && evidence["source"] == "artifact"
            && let Some(id) = evidence["scope"].as_str()
            && let Some(coverage) = metrics.delivery_recovery.get_mut(id)
        {
            coverage.observe(evidence);
        }
        // Reuse the scoped missing-range planner after crediting exact bytes.
        // Even a whole-artifact obligation only needs its remaining gaps.
        let recovery = originating_artifact_id.and_then(|id| {
            let coverage = metrics.delivery_recovery.get(&id)?;
            let refusal = delivery_recovery_refusal(std::iter::once((&id, coverage)));
            refusal["recovery"].as_array()?.first().cloned()
        });
        // Keep only unresolved ownership. Exact data and resolved recovery stay
        // in the existing evidence/history owners, not a growing cell ledger.
        metrics
            .delivery_recovery
            .retain(|_, coverage| !coverage.recovered());
        if let Some(evidence) = signal.and_then(|signal| signal.get("semantic_evidence"))
            && evidence["source"] == "artifact"
            && let Some(id) = evidence["scope"].as_str()
        {
            // Authenticated recovery is turn evidence, not a property of the
            // cell that happened to perform the read. Reconcile live siblings
            // under the same owner/lock as closed obligations.
            let turn_id = admission
                .metrics(cell_id.as_str())
                .and_then(|cell| cell.turn_id.clone());
            if let Some(ref turn_id) = turn_id {
                for cell in admission
                    .cells
                    .values_mut()
                    .filter(|cell| cell.turn_id.as_ref() == Some(turn_id))
                {
                    if let Some(required) = cell.delivery_recovery.get_mut(id) {
                        required.observe(evidence);
                        if required.recovered() {
                            cell.delivery_recovery.remove(id);
                        }
                    }
                }
                for cell in admission
                    .terminal_cells
                    .values_mut()
                    .filter(|cell| cell.turn_id.as_ref() == Some(turn_id))
                {
                    if let Some(required) = cell.delivery_recovery.get_mut(id) {
                        required.observe(evidence);
                        if required.recovered() {
                            cell.delivery_recovery.remove(id);
                        }
                    }
                }
            }
            admission.closed_recovery.retain(|owner, cells| {
                if turn_id.as_ref() != Some(owner) {
                    return true;
                }
                cells.retain_mut(|coverage| {
                    if let Some(required) = coverage.get_mut(id) {
                        required.observe(evidence);
                        if required.recovered() {
                            coverage.remove(id);
                        }
                    }
                    !coverage.is_empty()
                });
                !cells.is_empty()
            });
        }
        recovery
    }
}
