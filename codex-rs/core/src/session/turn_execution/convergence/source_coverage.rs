//! Owns which source bytes the turn has already been shown.

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::Value;

use super::super::TurnExecutionControl;
use super::super::tool_outcomes::CoverageSource;
use super::super::value_evidence_identity;

pub(super) enum SourceDelivery {
    Novel,
    Covered,
    Empty,
}

#[derive(Clone, Default, Eq, PartialEq, Serialize)]
pub(in crate::session::turn_execution) struct DeliveredSourceCoverage {
    #[serde(serialize_with = "serialize_coverage_ranges")]
    ranges: std::collections::BTreeMap<u64, u64>,
    query_proofs: BTreeSet<String>,
    #[serde(skip)]
    generation: u64,
}

fn serialize_coverage_ranges<S: serde::Serializer>(
    ranges: &std::collections::BTreeMap<u64, u64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(ranges.iter())
}

impl DeliveredSourceCoverage {
    fn insert_range(&mut self, mut start: u64, mut end: u64) -> bool {
        if let Some((&previous_start, &previous_end)) = self.ranges.range(..=start).next_back()
            && start <= previous_end
        {
            if end <= previous_end {
                return false;
            }
            self.ranges.remove(&previous_start);
            start = previous_start;
        }
        while let Some((&next_start, &next_end)) = self.ranges.range(start..).next()
            && next_start <= end
        {
            end = end.max(next_end);
            self.ranges.remove(&next_start);
        }
        self.ranges.insert(start, end);
        true
    }

    fn merge(&mut self, other: &Self) -> bool {
        let mut novel = false;
        for (&start, &end) in &other.ranges {
            novel |= self.insert_range(start, end);
        }
        for proof in &other.query_proofs {
            if !self.query_proofs.contains(proof) {
                self.query_proofs.insert(proof.clone());
                novel = true;
            }
        }
        if novel {
            self.generation = self.generation.saturating_add(1);
        }
        novel
    }
}

impl TurnExecutionControl {
    /// Native file snapshots and their retained artifacts share delivered bytes,
    /// not freshness. A new source hash or path always starts independent coverage.
    pub(super) fn observe_delivered_coverage(
        &mut self,
        evidence: &Value,
        artifact_id: Option<&str>,
        _mutation_revision: u64,
    ) -> Option<SourceDelivery> {
        let source = CoverageSource::from_evidence(evidence)?;
        let identity = evidence.get("identity")?;
        let sha256 = identity["sha256"].as_str()?;
        let scope = evidence.get("scope")?;
        let ranges = identity["ranges"]
            .as_array()?
            .iter()
            .map(|range| {
                let range = range.as_array()?;
                if range.len() != 2 {
                    return None;
                }
                let start = range[0].as_u64()?;
                let end = range[1].as_u64()?;
                (start <= end).then_some((start, end))
            })
            .collect::<Option<Vec<_>>>()?;
        let values = identity["values"].as_array()?;
        let key = value_evidence_identity(&serde_json::json!([source.as_str(), scope, sha256]))?;
        let mut delivered = DeliveredSourceCoverage {
            query_proofs: values.iter().filter_map(value_evidence_identity).collect(),
            ..DeliveredSourceCoverage::default()
        };
        for (start, end) in ranges {
            delivered.insert_range(start, end);
        }
        let previous = self.delivered_coverage.remove(&key);
        let mut current_changed = previous.is_none();
        let mut current = previous.unwrap_or_default();
        let before_generation = current.generation;
        let mut fingerprint_changed = false;
        if source == CoverageSource::Artifact
            && let Some(sources) = self.artifact_source_coverage.get_mut(&key)
        {
            for (source, imported) in sources {
                if let Some(coverage) = self.delivered_coverage.get_mut(source) {
                    // Import changes by other readers, but never rescan unchanged
                    // history merely because another recovery page arrived.
                    if *imported != coverage.generation || *imported == u64::MAX {
                        current_changed |= current.merge(coverage);
                    }
                    // Exact retained bytes update coverage, not source freshness.
                    fingerprint_changed |= coverage.merge(&delivered);
                    *imported = coverage.generation;
                }
            }
        }
        let novel = current.merge(&delivered);
        current_changed |= novel;
        fingerprint_changed |= current_changed && !self.artifact_source_coverage.contains_key(&key);
        if source == CoverageSource::ReadFile
            && let Some(id) = artifact_id
        {
            let artifact_key =
                value_evidence_identity(&serde_json::json!([CoverageSource::Artifact.as_str(), id, sha256]))?;
            // An existing standalone artifact ceases to be fingerprinted when
            // it becomes an alias for the first time.
            fingerprint_changed |= self.delivered_coverage.contains_key(&artifact_key)
                && !self.artifact_source_coverage.contains_key(&artifact_key);
            let imports = self.artifact_source_coverage.entry(artifact_key.clone()).or_default();
            let artifact = self.delivered_coverage.entry(artifact_key).or_default();
            if imports.get(&key) == Some(&before_generation) && before_generation < u64::MAX {
                artifact.merge(&delivered);
            } else {
                artifact.merge(&current);
            }
            imports.insert(key.clone(), current.generation);
        }
        // Coverage fingerprints deliberately exclude alias-only observations and import generations.
        if fingerprint_changed {
            self.evidence_fingerprint.take();
        }
        self.delivered_coverage.insert(key, current);
        Some(if novel {
            SourceDelivery::Novel
        } else if delivered.ranges.is_empty() && delivered.query_proofs.is_empty() {
            SourceDelivery::Empty
        } else {
            SourceDelivery::Covered
        })
    }
}
