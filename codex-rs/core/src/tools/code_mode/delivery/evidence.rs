use codex_code_mode::CellId;
use codex_tool_artifacts::{HistoricalAuthenticity, ToolOutputSelectorResult, ToolOutputSelectorStatus};
use serde_json::Value as JsonValue;
use sha2::Digest;
use sha2::Sha256;

use super::super::CodeModeService;
use super::super::delivery_recovery::DeliveryArtifactCoverage;
use super::super::delivery_recovery::LinePage;
use super::super::delivery_recovery::command_log_byte_range;
use super::super::delivery_recovery::delivery_recovery_refusal;
use super::super::delivery_recovery::retained_command_log;
use super::super::delivery_recovery::recoverable_command_log_byte_omissions;

// Missing context describes this page's exact byte gaps. A match cursor,
// shortened page, or missing enclosing item cannot be recovered this way.
fn command_search_gaps(row: &JsonValue, bytes: u64) -> Option<Vec<(u64, u64)>> {
    let page = &row["value"];
    if row["selector"]["kind"] != "search" || row["selector"]["enclosing"] == true
        || ToolOutputSelectorResult::row_status(row) != Some(ToolOutputSelectorStatus::Ok)
        || row["complete"] != false || page["coverage_complete"] != true
        || page["page_shortened"] == true || page["matches"].as_array()?.is_empty()
        || page["matches_returned"].as_u64() != Some(page["matches"].as_array()?.len() as u64)
    {
        return None;
    }
    let gaps = page["missing_context"].as_array()?;
    if gaps.is_empty() {
        return None;
    }
    gaps.iter().map(|gap| {
        let start = gap["start"].as_u64()?;
        let end = gap["end"].as_u64()?;
        (gap["kind"] == "bytes" && start < end && end <= bytes).then_some((start, end))
    }).collect()
}

impl CodeModeService {
    pub(in crate::tools::code_mode) fn record_delivery_evidence(
        &self,
        cell_id: &CellId,
        native_name: Option<&str>,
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
        let log_bytes = (native_name == Some("read_tool_output"))
            .then(|| retained_command_log(value)).flatten();
        let parsed_lines = log_bytes.and_then(|bytes| {
            value["results"].as_array()?.iter()
                .filter(|row| row["selector"]["kind"] == "lines")
                .map(|row| LinePage::read(row, bytes))
                .collect::<Option<Vec<_>>>()
        });
        let line_pages = parsed_lines.as_deref().unwrap_or_default();
        // Complete log reads already emit semantic evidence. For a partial
        // response validate each literal byte body, never its unread suffix.
        let parsed_bytes = log_bytes.filter(|_| value["complete"] == false).and_then(|bytes| {
            value["results"].as_array()?.iter()
                .filter(|row| row["selector"]["kind"] == "bytes" && row.get("canonical_range").is_some())
                .map(|row| command_log_byte_range(row, bytes))
                .collect::<Option<Vec<_>>>()
        });
        let mut admission = self.lock_packets();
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
                        ..Default::default()
                    });
                if coverage.sha256 == sha256 && coverage.bytes == bytes {
                    coverage.required_ranges.clear();
                    coverage.pending_lines.clear();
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
        if !recovery_only && native_name.is_some() && value["complete"] == false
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
            let omissions = (native_name == Some("read_tool_output"))
                .then(|| recoverable_command_log_byte_omissions(value))
                .flatten();
            let omission_bounds_known = omissions.is_some();
            let mut required_ranges = omissions.unwrap_or_default();
            let mut delivered_ranges = Vec::new();
            let mut unauthenticated = false;
            for result in results {
                match (result["complete"] == true, range(result)) {
                    (true, delivered) => delivered_ranges.extend(delivered),
                    (false, Some(required)) if native_name == Some("read_tool_output")
                        && value["historical_authenticity"] == HistoricalAuthenticity::Unverified.as_str()
                        && result["selector"]["kind"] == "lines" =>
                    {
                        if parsed_lines.is_some() {
                            // Keep a scoped requirement even before the terminal
                            // byte offset is known. record_line credits only the
                            // actual body and tracks the outstanding cursor.
                            required_ranges.push(required);
                        } else {
                            unauthenticated = true;
                        }
                    }
                    (false, None) if result["selector"]["kind"] == "search" => {
                        if let Some(gaps) = log_bytes.and_then(|bytes| command_search_gaps(result, bytes)) {
                            required_ranges.extend(gaps);
                        } else {
                            unauthenticated = true;
                        }
                    }
                    (false, Some((start, end))) if native_name == Some("read_tool_output")
                        && value["historical_authenticity"] == HistoricalAuthenticity::Unverified.as_str()
                        && value["retained_artifact_complete"] == true
                        && result["selector"]["kind"] == "bytes" =>
                    {
                        if parsed_bytes.is_some() && let Some(limit) = result["selector"]["end"].as_u64() {
                            required_ranges.push((start, limit));
                            delivered_ranges.push((start, end));
                        } else {
                            unauthenticated = true;
                        }
                    }
                    (false, Some(required)) => required_ranges.push(required),
                    (false, None)
                        if omission_bounds_known
                            && ToolOutputSelectorResult::row_status(result) == Some(ToolOutputSelectorStatus::AggregateOmitted) => {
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
                            source_thread_id: log_bytes.and_then(|_| value["source_thread_id"].as_str()).map(str::to_owned),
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
                    for &page in line_pages {
                        coverage.record_line(page, true);
                    }
                }
            }
        }
        let artifact_evidence = signal
            .and_then(|signal| signal.get("semantic_evidence"))
            .filter(|evidence| evidence["source"] == "artifact")
            .and_then(|evidence| Some((evidence["scope"].as_str()?, evidence)));
        if let Some((id, evidence)) = artifact_evidence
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
        let byte_ranges = parsed_bytes.as_deref().unwrap_or_default();
        let log_id = value["artifact_id"].as_str()
            .filter(|_| !line_pages.is_empty() || !byte_ranges.is_empty());
        if let Some(id) = log_id.or_else(|| artifact_evidence.map(|(id, _)| id))
            && let Some(turn_id) = admission.metrics(cell_id.as_str()).and_then(|cell| cell.turn_id.clone())
        {
            // Authenticated recovery is turn evidence, not a property of the
            // cell that happened to perform the read. Reconcile live siblings
            // under the same owner/lock as closed obligations.
            let observe = |coverage: &mut std::collections::HashMap<String, DeliveryArtifactCoverage>| {
                if let Some(required) = coverage.get_mut(id) {
                    if let Some((scope, evidence)) = artifact_evidence && scope == id {
                        required.observe(evidence);
                    }
                    if log_id == Some(id) && log_bytes == Some(required.bytes)
                        && value["canonical_sha256"].as_str() == Some(required.sha256.as_str())
                    {
                        if !byte_ranges.is_empty() {
                            required.cover(byte_ranges.iter().copied());
                        }
                        for &page in line_pages {
                            required.record_line(page, false);
                        }
                    }
                    if required.recovered() {
                        coverage.remove(id);
                    }
                }
            };
            for cell in admission.turn_cells_mut(&turn_id) {
                observe(&mut cell.delivery_recovery);
            }
            if let Some(cells) = admission.closed_recovery.get_mut(&turn_id) {
                cells.retain_mut(|coverage| {
                    observe(coverage);
                    !coverage.is_empty()
                });
                if cells.is_empty() {
                    admission.closed_recovery.remove(&turn_id);
                }
            }
        }
        recovery
    }
}
