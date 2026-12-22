//! Project recorded read coverage without opening or refreshing the source.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use codex_protocol::models::ResponseItem;
use codex_tool_artifacts::ToolOutputSelectorResult;
use codex_tool_artifacts::ToolOutputSelectorStatus;
use serde::Deserialize;
use serde_json::Value;

use super::SourceDependencyV1;
use super::ToolHistoryState;
use super::canonical_model_visible_output_text;
use super::sha256;
use super::source_dependency_overlaps;
use super::source_locator_key;
use super::textual_output_body;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvidenceAttribution {
    Recorded,
    Unknown,
}

impl EvidenceAttribution {
    pub(super) fn from_recorded(recorded: bool) -> Self {
        if recorded { Self::Recorded } else { Self::Unknown }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Recorded => "recorded",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum ReadCoverage { Full, Partial }

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum ReadFreshness { Unverified, Invalidated }

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum PathObservation { Observed, Unknown }

pub(super) fn selector_succeeded(result: &Value) -> bool {
    ToolOutputSelectorResult::row_status(result) == Some(ToolOutputSelectorStatus::Ok)
}

pub(super) fn selected_parts(value: &Value) -> impl Iterator<Item = &Value> {
    value["results"].as_array().into_iter().flatten()
        .filter(|result| selector_succeeded(result))
        .flat_map(|result| std::iter::once(result).chain(
            result["value"]["hydrated_ranges"].as_array().into_iter().flatten(),
        ))
}

fn merged_byte_ranges(ranges: &mut [(u64, u64)]) -> Vec<(u64, u64)> {
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for &(start, end) in ranges.iter() {
        if let Some(last) = merged.last_mut().filter(|last| start <= last.1) {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

/// Count delivered payloads, including partial search pages; coordinates or
/// retained recovery addresses alone do not establish obtained coverage.
fn collect_obtained_read_ranges(
    value: &serde_json::Value,
    size: u64,
    ranges: &mut Vec<(u64, u64)>,
) {
    for range in value["delivered_ranges"].as_array().into_iter().flatten() {
        if let (Some(start), Some(end)) = (range[0].as_u64(), range[1].as_u64())
            && start <= end
            && end <= size
        {
            ranges.push((start, end));
        }
    }
    for part in selected_parts(value) {
        let range = &part["canonical_range"];
        if let (Some(start), Some(end)) = (range["start"].as_u64(), range["end"].as_u64())
            && start <= end
            && end <= size
            && (part["text"]
                .as_str()
                .is_some_and(|text| text.len() as u64 == end - start)
                || (part["data_base64"].is_string()
                    && part["exact_bytes"].as_u64() == Some(end - start))
                || part["data_hex"].as_str().is_some_and(|hex| {
                    (end - start).checked_mul(2) == Some(hex.len() as u64)
                        && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
                }))
        {
            ranges.push((start, end));
        }
    }
}

/// Bind acquisition to its source revision and resolved selections without
/// retaining payloads. Delivery, retention and whole-file coverage stay distinct;
/// none of these fields certifies semantic examination.
pub fn compact_read_evidence(value: &serde_json::Value) -> serde_json::Value {
    Value::Object(read_evidence_fields(value, ReadEvidenceView::History))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadEvidenceView {
    History,
    Receipt,
}

pub(super) fn read_evidence_fields(value: &Value, view: ReadEvidenceView) -> serde_json::Map<String, Value> {
    let mut pin = serde_json::Map::new();
    for key in [
        "path",
        "environment_id",
        "canonical_uri",
        "source_sha256",
        "canonical_sha256",
        "source_encoding",
        "source_bytes",
        "selector_encoding",
        "selector_coordinate_space",
        "canonical_bytes",
        "git_source",
        "read_mode",
        "file_revision",
        "file_bytes",
        "artifact_id",
        "retained_bytes",
        "retained_artifact_complete",
        "complete",
        "delivered_selection_complete",
        "selection_status",
        "file_complete",
        "selector_bindings",
        "selector_errors",
        "selector_bindings_omitted",
        "selector_errors_omitted",
        "continuation",
        "continuation_stop",
        "range_recovery",
    ] {
        if let Some(value) = value.get(key) {
            pin.insert(key.into(), value.clone());
        }
    }
    let mut ranges = Vec::new();
    collect_obtained_read_ranges(
        value,
        value["canonical_bytes"]
            .as_u64()
            .or_else(|| value["file_bytes"].as_u64())
            .unwrap_or(0),
        &mut ranges,
    );
    let mut merged = merged_byte_ranges(&mut ranges);
    pin.insert(
        "coverage_history_complete".into(),
        serde_json::json!(value["coverage_history_complete"] != false && merged.len() <= 64),
    );
    merged.truncate(64);
    pin.insert("delivered_ranges".into(), serde_json::json!(merged));
    insert_selector_evidence(&mut pin, value, view);
    pin.insert("historical_source".into(), true.into());
    if value["artifact_id"].is_string() {
        pin.insert("recovery_tool".into(), "read_tool_output".into());
    }
    pin
}

pub(super) fn insert_selector_evidence(
    pin: &mut serde_json::Map<String, Value>,
    value: &Value,
    view: ReadEvidenceView,
) {
    if let Some(results) = value["results"].as_array() {
        pin.insert(
            "results".into(),
            results
                .iter()
                .map(|result| {
                    let mut selected = serde_json::Map::new();
                    for key in [
                        "selector",
                        "status",
                        "complete",
                        "canonical_range",
                        "message",
                        "continuation",
                        "child_selectors",
                    ] {
                        if key == "message" && view == ReadEvidenceView::History {
                            continue;
                        }
                        if let Some(detail) = result.get(key) {
                            selected.insert(key.into(), detail.clone());
                        }
                    }
                    serde_json::Value::Object(selected)
                })
                .collect::<Vec<_>>()
                .into(),
        );
    }
}

pub(super) const FORGOTTEN_COVERAGE: &str = "forgotten_coverage";

pub(super) fn recovered_byte_range(selector: &Value) -> Option<(u64, u64)> {
    if selector["kind"] != "bytes" {
        return None;
    }
    let start = selector["start"].as_u64()?;
    let end = selector["end"].as_u64()?;
    (start <= end).then_some((start, end))
}

/// Keep continuous coverage as intervals before bounding the directory. The
/// loss marker records actual eviction; reaching capacity is not eviction.
pub(super) fn merge_recovered_selectors(ranges: &mut Vec<serde_json::Value>, incoming: &[serde_json::Value]) {
    let mut forgotten = false;
    let mut bytes = Vec::new();
    let mut other = Vec::new();
    for selector in ranges.iter().chain(incoming) {
        if selector["kind"] == FORGOTTEN_COVERAGE {
            forgotten = true;
        } else if let Some(range) = recovered_byte_range(selector) {
            bytes.push(range);
        } else if !other.contains(selector) {
            other.push(selector.clone());
        }
    }
    other.extend(
        merged_byte_ranges(&mut bytes)
            .into_iter()
            .map(|(start, end)| serde_json::json!({"kind":"bytes", "start":start, "end":end})),
    );
    forgotten |= other.len() > 64;
    let limit = if forgotten { 63 } else { 64 };
    if other.len() > limit {
        other.drain(..other.len() - limit);
    }
    if forgotten {
        other.push(serde_json::json!({"kind":FORGOTTEN_COVERAGE}));
    }
    *ranges = other;
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadStatusQuery {
    pub source_sha256: Option<String>,
    pub snapshot_id: Option<String>,
    /// Internal: select by retained-representation hash (decoded for UTF-16).
    #[serde(skip)]
    pub canonical_sha256: Option<String>,
    #[serde(default)]
    pub snapshot_offset: usize,
    #[serde(default)]
    pub range_offset: usize,
    #[serde(default)]
    pub artifact_offset: usize,
}

type ReadStatusRepresentation = (String, Option<String>, Option<u64>);
type ReadStatusSnapshotIdentity = (
    Option<String>,
    Option<String>,
    String,
    u64,
    Option<String>,
    Option<ReadStatusRepresentation>,
);

fn read_status_snapshot_id(identity: &ReadStatusSnapshotIdentity) -> Option<String> {
    // Keep the original tuple encoding for default UTF-8 snapshot IDs.
    let serialized = match &identity.5 {
        Some(_) => serde_json::to_string(identity),
        None => serde_json::to_string(&(
            &identity.0, &identity.1, &identity.2, identity.3, &identity.4,
        )),
    }.ok()?;
    Some(sha256(serialized.as_bytes()))
}

#[derive(Default)]
struct ReadStatusSnapshotCoverage {
    ranges: Vec<(u64, u64)>,
    artifacts: BTreeSet<String>,
    current: bool,
    forgotten: bool,
    observed: Option<usize>,
}

impl ToolHistoryState {
    /// Derive obtained byte coverage from existing output records. This does
    /// not read source, refresh evidence, or assert model/semantic inspection.
    pub fn read_status_page(
        &self,
        paths: &[PathBuf],
        environment_id: Option<&str>,
        items: &[ResponseItem],
        query: &ReadStatusQuery,
    ) -> serde_json::Value {
        let requested = paths
            .iter()
            .map(|path| SourceDependencyV1::new(path, false).path)
            .collect::<BTreeSet<_>>();
        let order = self
            .observation_order
            .iter()
            .enumerate()
            .map(|(index, call)| (call.as_str(), index))
            .collect::<BTreeMap<_, _>>();
        let mut outputs = BTreeMap::new();
        for candidate in self
            .candidates
            .values()
            .filter(|candidate| candidate.tool_identity == "read_file")
        {
            outputs.insert(
                candidate.call_id.clone(),
                (
                    Cow::Borrowed(candidate.bounded_model_output.as_str()),
                    candidate.source_dependencies_current,
                    &candidate.source_dependencies,
                ),
            );
        }
        for item in items {
            if let Some((call, body)) = textual_output_body(item)
                && let Some(observation) = self.workspace_evidence.get(call)
                && observation.successful
                && let Some(output) = canonical_model_visible_output_text(body)
            {
                outputs.insert(
                    call.to_string(),
                    (
                        output,
                        observation.source_dependencies_current,
                        &observation.source_dependencies,
                    ),
                );
            }
        }
        for nested in self
            .code_mode_nested_evidence
            .values()
            .flat_map(|calls| calls.iter())
        {
            if nested.1.observation.successful {
                outputs.insert(
                    nested.0.clone(),
                    (
                        Cow::Borrowed(nested.1.output.as_str()),
                        nested.1.observation.source_dependencies_current,
                        &nested.1.observation.source_dependencies,
                    ),
                );
            }
        }
        // Resolve representation precedence before filtering; otherwise an
        // older candidate could survive a newer, out-of-scope observation.
        // Unknown/legacy scopes still decode, and directories remain recursive.
        // Parse each winning representation only long enough to accumulate
        // its coverage facts for a requested path; do not retain parsed bodies.
        let mut snapshots_by_path = requested
            .iter()
            .map(|path| (source_locator_key(path), BTreeMap::new()))
            .collect::<BTreeMap<_, BTreeMap<ReadStatusSnapshotIdentity, ReadStatusSnapshotCoverage>>>();
        let mut snapshot_id_matches = BTreeMap::new();
        for (call, (output, current, _)) in outputs.into_iter().filter(|(_, (_, _, dependencies))| {
            dependencies.is_empty()
                || dependencies.iter().any(|dependency| {
                    requested
                        .iter()
                        .any(|path| source_dependency_overlaps(dependency, path))
                })
        }) {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&output) else {
                continue;
            };
            let Some(source) = value["path"].as_str() else {
                continue;
            };
            let source = SourceDependencyV1::new(Path::new(source), false).path;
            let Some(snapshots) = snapshots_by_path.get_mut(source_locator_key(&source).as_ref())
            else {
                continue;
            };
            let environment = value["environment_id"].as_str();
            let uri = value["canonical_uri"].as_str();
            if environment_id.is_some() && environment.is_some() && environment_id != environment {
                continue;
            }
            let (Some(hash), Some(size)) = (
                value["source_sha256"].as_str(),
                value["canonical_bytes"].as_u64(),
            ) else {
                continue;
            };
            // Recovery ranges belong to the retained representation, not
            // the original UTF-16 byte hash. Keep re-encodings distinct.
            let canonical_hash = value["canonical_sha256"].as_str().unwrap_or(hash);
            if query.source_sha256.as_deref().is_some_and(|selected| selected != hash)
                || query.canonical_sha256.as_deref().is_some_and(|selected| selected != canonical_hash)
            {
                continue;
            }
            // UTF-8 is the default representation; older records spell it out.
            let encoding = value["source_encoding"].as_str().filter(|encoding| *encoding != "utf-8");
            // Only a non-default representation joins the identity, so
            // UTF-8 snapshot IDs from earlier builds and sessions still match.
            let representation = (canonical_hash != hash || encoding.is_some()).then(|| {
                (canonical_hash.to_string(), encoding.map(str::to_string), value["source_bytes"].as_u64())
            });
            // Legacy records have unknown attribution. Keep each separate;
            // matching bytes/path do not establish a shared source environment.
            let legacy = (environment.is_none() || uri.is_none()).then(|| call.clone());
            let identity = (
                environment.map(str::to_string),
                uri.map(str::to_string),
                hash.to_string(),
                size,
                legacy,
                representation,
            );
            if let Some(selected) = query.snapshot_id.as_deref() {
                let matches = if let Some(matches) = snapshot_id_matches.get(&identity) {
                    *matches
                } else {
                    let matches = read_status_snapshot_id(&identity).as_deref() == Some(selected);
                    snapshot_id_matches.insert(identity.clone(), matches);
                    matches
                };
                if !matches {
                    continue;
                }
            }
            let snapshot = snapshots.entry(identity).or_default();
            snapshot.current |= current;
            snapshot.observed = snapshot.observed.max(order.get(call.as_str()).copied());
            snapshot.forgotten |= value["coverage_history_complete"] == false;
            snapshot.forgotten |= self.recovered_ranges.contains_key(&call);
            let recovered = value["artifact_id"].as_str()
                .filter(|id| self.artifact_identity(id) == Some((size, canonical_hash)))
                .and_then(|id| self.recovered_artifacts.get(id))
                .filter(|coverage| coverage.bytes == size && coverage.sha256 == canonical_hash);
            snapshot.forgotten |= recovered.is_some_and(|coverage| {
                coverage
                    .legacy_selectors_saturated
                    .unwrap_or(coverage.selectors.len() >= 64)
            });
            collect_obtained_read_ranges(&value, size, &mut snapshot.ranges);
            if let Some(artifact) = value["artifact_id"].as_str() {
                snapshot.artifacts.insert(artifact.to_string());
            }
            // Recovery selectors are retained only after successful exact
            // delivery. Byte selectors compose without reopening snapshots;
            // other selectors remain unknown rather than inferred as bytes.
            for selector in recovered.into_iter().flat_map(|coverage| &coverage.selectors) {
                snapshot.forgotten |= selector["kind"] == FORGOTTEN_COVERAGE;
                if let Some(range) = recovered_byte_range(selector).filter(|&(_, end)| end <= size) {
                    snapshot.ranges.push(range);
                }
            }
        }
        let rows = paths.iter().map(|path| {
            let key = SourceDependencyV1::new(path, false).path;
            let path_snapshots = snapshots_by_path.get_mut(source_locator_key(&key).as_ref());
            let mut snapshots = path_snapshots.into_iter().flatten().collect::<Vec<_>>();
            snapshots.sort_by(|left, right| right.1.observed.cmp(&left.1.observed).then_with(|| left.0.cmp(right.0)));
            let total = snapshots.len();
            let snapshots = snapshots.into_iter().skip(query.snapshot_offset).take(8).filter_map(|(identity, coverage)| {
                let id = match &query.snapshot_id {
                    Some(selected) => selected.clone(),
                    None => read_status_snapshot_id(identity)?,
                };
                let (environment, uri, hash, size, legacy, representation) = identity;
                let ReadStatusSnapshotCoverage { ranges, artifacts, current, forgotten, observed } = coverage;
                let (size, current, forgotten) = (*size, *current, *forgotten);
                let merged = merged_byte_ranges(ranges);
                let covered = merged.iter().map(|(start, end)| end - start).sum::<u64>();
                let mut missing = Vec::new();
                let mut end = 0;
                for &(start, next) in &merged {
                    if start > end { missing.push((end, start)); }
                    end = next;
                }
                if end < size { missing.push((end, size)); }
                let mut snapshot = serde_json::json!({"snapshot_id":id, "source_sha256":hash, "canonical_bytes":size,
                    "environment_id":environment, "canonical_uri":uri,
                    "source_attribution":EvidenceAttribution::from_recorded(legacy.is_none()).as_str(),
                    "observation_recency":EvidenceAttribution::from_recorded(observed.is_some()).as_str(),
                    "coverage": if covered == size {ReadCoverage::Full} else {ReadCoverage::Partial},
                    "obtained_bytes":covered, "obtained_ranges":merged.iter().skip(query.range_offset).take(64).collect::<Vec<_>>(),
                    "omitted_obtained_ranges":merged.len().saturating_sub(query.range_offset.saturating_add(64)),
                    "next_range_offset": (merged.len().max(missing.len()) > query.range_offset.saturating_add(64)).then(|| query.range_offset.saturating_add(64)),
                    "coverage_history_complete": !forgotten,
                    "unknown_ranges": if forgotten { missing.iter().skip(query.range_offset).take(64).collect::<Vec<_>>() } else { Vec::new() },
                    "unread_ranges": if forgotten { Vec::new() } else { missing.iter().skip(query.range_offset).take(64).collect::<Vec<_>>() },
                    "omitted_unknown_ranges":if forgotten { missing.len().saturating_sub(query.range_offset.saturating_add(64)) } else { 0 },
                    "omitted_unread_ranges":if forgotten { 0 } else { missing.len().saturating_sub(query.range_offset.saturating_add(64)) },
                    "artifact_ids":artifacts.iter().skip(query.artifact_offset).take(8).collect::<Vec<_>>(),
                    "omitted_artifact_ids":artifacts.len().saturating_sub(query.artifact_offset.saturating_add(8)),
                    "next_artifact_offset":(artifacts.len() > query.artifact_offset.saturating_add(8)).then(|| query.artifact_offset.saturating_add(8)),
                    "freshness":if current {ReadFreshness::Unverified} else {ReadFreshness::Invalidated}});
                // Like read_file, UTF-8 snapshots omit identities and labels
                // that only a decoded snapshot distinguishes.
                if let Some((canonical_hash, source_encoding, source_bytes)) = representation {
                    if canonical_hash != hash {
                        snapshot["canonical_sha256"] = serde_json::json!(canonical_hash);
                    }
                    if let Some(encoding) = source_encoding {
                        snapshot["source_encoding"] = serde_json::json!(encoding);
                        snapshot["source_bytes"] = serde_json::json!(source_bytes);
                        snapshot["selector_coordinate_space"] = serde_json::json!("decoded_utf8");
                    }
                }
                Some(snapshot)
            }).collect::<Vec<_>>();
            serde_json::json!({"path":path, "status":if total == 0 {PathObservation::Unknown} else {PathObservation::Observed},
                "snapshots":snapshots, "omitted_snapshots":total.saturating_sub(query.snapshot_offset.saturating_add(8)),
                "next_snapshot_offset":(total > query.snapshot_offset.saturating_add(8)).then(|| query.snapshot_offset.saturating_add(8))})
        }).collect::<Vec<_>>();
        serde_json::json!({"paths":rows, "scope":"obtained snapshot bytes, not model-visible or semantic read coverage; missing history is unknown; no freshness check performed"})
    }
}
