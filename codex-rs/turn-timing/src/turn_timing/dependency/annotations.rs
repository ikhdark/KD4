//! Applies caller repeat labels to unsplit graph nodes.

use std::collections::BTreeMap;

use codex_protocol::protocol::TurnTiming;
use codex_protocol::timing::TurnTimingDependencyNodeKind as Kind;

use super::Lane;
use super::covers;
use super::inputs::Attempt;

pub(super) fn repeat_annotations(
    timing: &TurnTiming,
    lanes: BTreeMap<String, Lane>,
    retry_attempts: BTreeMap<String, Vec<Attempt<'_>>>,
    nodes: &mut BTreeMap<String, codex_protocol::timing::TurnTimingDependencyNode>,
) {
    if let Some(rows) = timing.measurement_evidence.as_ref()
        .and_then(|evidence| evidence["dependencyNodes"].as_array()) {
        let unsplit = |id: &str| !retry_attempts.contains_key(id)
            && lanes.get(id).is_some_and(|lane| lane.cuts.len() <= 2
                && (lane.kind == Kind::Model || covers(&lane.handler, lane.start, lane.end))
                && lane.waits.is_empty());
        for annotation in rows {
            let Some(id) = annotation["id"].as_str() else { continue; };
            let repeat = annotation["repeatOf"].as_str();
            // A whole-operation comparison needs both complete unsplit lanes.
            if !unsplit(id) || repeat.is_some_and(|prior| !unsplit(prior) || !nodes.contains_key(prior)) {
                continue;
            }
            if let Some(row) = nodes.get_mut(id) {
                row.repeat_of = repeat.map(str::to_owned);
                row.work_identity = annotation["workIdentity"].as_str().map(str::to_owned);
                row.input_identity = annotation["inputIdentity"].as_str().map(str::to_owned);
                row.necessity = annotation["necessity"].as_str().map(str::to_owned);
                // A label must not replace or impersonate native endpoint evidence.
                if row.evidence_ref.is_none() {
                    row.evidence_ref = annotation["evidenceRef"].as_str()
                        .filter(|reference| !reference.starts_with("requestOwnerClosures:")
                            && !reference.starts_with("toolOwnerClosures:"))
                        .map(str::to_owned);
                }
                row.necessity_evidence = annotation["necessityEvidence"].as_array().into_iter().flatten()
                    .filter_map(|reference| reference.as_str().map(str::to_owned)).collect();
            }
        }
    }
}
