//! Examine prepared endpoints against the committed turn history, before
//! publication. No filesystem reads, model decisions or retry limits here.
use std::collections::HashMap;

use codex_apply_patch::ApplyPatchAction;
use codex_apply_patch::ApplyPatchFileChange;
use codex_utils_path_uri::PathUri;
use serde_json::Value;
use serde_json::json;

use super::TrackedPath;
use super::TurnDiffTracker;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProposedEndpoint {
    PreimageChanged,
    PriorTurnEdit,
    PriorNetZero,
    RemovesCreatedFile,
    RestoresBaseline,
    ReversesLastWrite,
    RevisesPriorChange,
    Unavailable,
    Unchanged,
}

impl ProposedEndpoint {
    /// Someone else changed the file, or the patch undoes this turn's own work.
    /// That a file was edited before is no news to the model that edited it.
    pub(crate) fn may_be_unintended(self) -> bool {
        matches!(self, Self::PreimageChanged | Self::ReversesLastWrite | Self::RestoresBaseline)
    }
}

impl TurnDiffTracker {
    /// Inspect every repeat, including a second edit whose span evidence is
    /// incomplete. The committed audit alone attributes actual overlap: a
    /// prepared change can still be cancelled, rebased or partially published.
    pub(crate) fn review_reedit<'a>(&self, action: &'a ApplyPatchAction) -> Option<Value> {
        if !self.valid {
            return None;
        }
        let history = self.edit_history.files();
        let cold_turn = self.native_patch_paths.is_empty();
        if cold_turn && history.is_empty() {
            return None;
        }
        let mut results = Vec::new();
        let mut sources = None;
        // Use this preparation's continuity endpoints, not an older binding of
        // the spelling. A new alias can name a prior publication (or vice versa).
        let endpoints = action.mutation_endpoints().collect::<HashMap<_, _>>();
        // None means no snapshot; Some(None) is an observed absent destination.
        let mut review = |uri: &PathUri, source: Option<Option<&'a str>>, proposed: Option<&str>| {
            let endpoint = endpoints.get(uri).copied().unwrap_or(uri);
            let path = &TrackedPath::new(&endpoint.to_path_buf());
            let prior = history.get(path);
            let this_turn = self.native_patch_paths.contains_key(path);
            if !this_turn && prior.is_none() {
                return;
            }
            let edits = self.edit_audit.files.get(path);
            let tracked = self.current_by_path.get(path).map(|item| item.content.as_str());
            let baseline = self.baseline_by_path.get(path).map(|item| item.content.as_str());
            // A delete, move or revised instruction can end the overlap streak
            // without erasing a known endpoint (including known absence).
            let state = if !this_turn {
                ProposedEndpoint::PriorTurnEdit
            } else if self.unavailable_paths.contains(path) {
                ProposedEndpoint::Unavailable
            } else if source != Some(tracked) {
                ProposedEndpoint::PreimageChanged
            } else if proposed == tracked {
                ProposedEndpoint::Unchanged
            } else if proposed.is_none() && baseline.is_none() {
                ProposedEndpoint::RemovesCreatedFile
            } else if proposed == baseline {
                ProposedEndpoint::RestoresBaseline
            } else if edits.is_some_and(|prior| {
                self.prior_patch_input(prior.last, path) == Some(proposed)
            }) {
                ProposedEndpoint::ReversesLastWrite
            } else if tracked == baseline {
                ProposedEndpoint::PriorNetZero
            } else {
                ProposedEndpoint::RevisesPriorChange
            };
            results.push((
                self.display_path(path),
                edits.map(|prior| (prior.first, prior.last, prior.writes)),
                state,
                prior,
                source.filter(|_| this_turn && state != ProposedEndpoint::Unchanged),
                edits,
            ));
        };
        for (uri, change) in action.changes() {
            match change {
                ApplyPatchFileChange::Add { content } => {
                    review(uri, Some(action.destination_preimage(uri)), Some(content));
                }
                ApplyPatchFileChange::Delete { content } => review(uri, Some(Some(content)), None),
                ApplyPatchFileChange::Update { new_content, move_path, .. } => {
                    // Session totals alone never justify rebuilding preimages.
                    let source = if cold_turn {
                        None
                    } else {
                        sources.get_or_insert_with(|| action.preview_preimages()).get(uri).copied()
                    };
                    if let Some(dest) = move_path {
                        review(uri, source.map(Some), None);
                        review(dest, Some(action.destination_preimage(dest)), Some(new_content));
                    } else {
                        review(uri, source.map(Some), Some(new_content));
                    }
                }
            }
        }
        if results.is_empty() {
            return None;
        }
        // Routine repeats must not displace conflicts from the bounded sample.
        results.sort_unstable_by(|a, b| b.2.may_be_unintended().cmp(&a.2.may_be_unintended())
            .then_with(|| (&a.0, a.1, &a.2).cmp(&(&b.0, b.1, &b.2))));
        let total = results.len();
        let files = results.into_iter().take(8).map(|(path, streak, state, prior, source, edits)| {
            let mut file = json!({
                "path": path, "proposed_endpoint": state, "prior_publication": prior,
                "continuous_edits": streak.map(|(first, last, writes)| json!({
                    "first_operation": first, "last_operation": last, "prior_writes": writes,
                })),
            });
            if let Some(source) = source {
                // This is the verified proposal's input, not a readback of the
                // eventual publication. Never project old lines across a gap.
                let mut preimage = match source {
                    Some(text) => json!({"sha256": crate::tool_history::sha256(text.as_bytes())}),
                    None => json!({"absent": true}),
                };
                if !matches!(state, ProposedEndpoint::PreimageChanged | ProposedEndpoint::Unavailable)
                    && let Some(edits) = edits
                {
                    let lines = edits.first_lines.iter().filter(|range| !range.is_empty()).take(4)
                        .map(|range| json!({"start_line": range.start + 1, "end_line": range.end}))
                        .collect::<Vec<_>>();
                    if !lines.is_empty() {
                        preimage["prior_edit_lines_sample"] = Value::Array(lines);
                    }
                }
                file["prepared_preimage"] = preimage;
            }
            file
        }).collect::<Vec<_>>();
        Some(json!({"kind": "reedit_preflight", "files": files, "total": total}))
    }
}
