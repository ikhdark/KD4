//! Join native verification and run records to recorded candidate revisions, without reading historical paths from disk.

use super::Session;
use crate::session::candidate::{COMMAND_EDITS, RUNS_OF_CHANGES};
use crate::session::turn_context::TurnContext;
use codex_protocol::protocol::{EventMsg, RolloutItem};
use codex_utils_absolute_path::normalize_for_native_workdir;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

const SCOPE: &str = "Local recorded paths only. A pin mismatch requires reconciliation against current source, not automatic replay. Runs link files, not behavior. Missing history, unbound inputs and later external edits stay unknown.";
const LIMIT: usize = 64;

#[derive(Default)]
pub(super) struct Observations {
    edits: VecDeque<(PathBuf, usize, Option<String>)>,
    runs: VecDeque<Value>,
    workloads: VecDeque<Value>,
    omitted: usize,
}

impl Observations {
    pub(super) fn edit(&mut self, index: usize, path: &Path, digest: Option<&str>) {
        if self.edits.len() == LIMIT {
            self.edits.pop_front();
            self.omitted += 1;
        }
        self.edits.push_back((normalize_for_native_workdir(path), index, digest.map(str::to_owned)));
    }

    pub(super) fn observe(&mut self, index: usize, item: &RolloutItem, session: &Session) {
        match item {
            RolloutItem::SessionDiagnostics(row) if row.thread_id == session.thread_id => {
                for record in &row.observations {
                    let data = &record["data"];
                    match record["kind"].as_str() {
                        Some(COMMAND_EDITS) => {
                            for edit in data["edits"].as_array().into_iter().flatten() {
                                if let Some(path) = edit["path"].as_str()
                                    && (edit["after"].is_null() || edit["after_sha256"].is_string())
                                {
                                    self.edit(index, Path::new(path), edit["after_sha256"].as_str());
                                }
                            }
                        }
                        Some(RUNS_OF_CHANGES) => {
                            for (ordinal, run) in data["runs"].as_array().into_iter().flatten().enumerate() {
                                if self.runs.len() == LIMIT {
                                    self.runs.pop_front();
                                    self.omitted += 1;
                                }
                                let files = run["files"].as_array().map(Vec::as_slice).unwrap_or_default();
                                let revisions = run["revisions"].as_array().map(Vec::as_slice).unwrap_or_default();
                                self.runs.push_back(json!({
                                    "rollout_item_index": index, "run":ordinal, "turn_id":data["turn_id"],
                                    "started_at_ms":run["started_at_ms"], "evidence":run["evidence"],
                                    "occurrence":run["occurrence"], "thread_id":run["thread_id"],
                                    "call_id":run["call_id"], "covered":run["covered"],
                                    "failure":run["failure"], "case_sha256":run["case_sha256"],
                                    "revisions":&revisions[..revisions.len().min(LIMIT)],
                                    "files":&files[..files.len().min(LIMIT)], "file_count":files.len(),
                                }));
                            }
                        }
                        _ => {}
                    }
                }
            }
            RolloutItem::EventMsg(EventMsg::TurnComplete(end)) => {
                self.terminal(&end.turn_id, end.timing.as_ref().and_then(|t| t.measurement_evidence.as_ref()), session);
            }
            RolloutItem::EventMsg(EventMsg::TurnAborted(end)) => {
                if let Some(turn) = &end.turn_id {
                    self.terminal(turn, end.timing.as_ref().and_then(|t| t.measurement_evidence.as_ref()), session);
                }
            }
            _ => {}
        }
    }

    fn terminal(&mut self, turn: &str, evidence: Option<&Value>, session: &Session) {
        let Some(record) = evidence else { return };
        let owner = &record["causalIdentity"];
        if owner["session"] == session.thread_id.to_string() && owner["turn"] == turn {
            self.workloads(turn, &record["turnReview"]["behavioralEvidence"]);
        }
    }

    fn workloads(&mut self, turn: &str, ledger: &Value) {
        for entry in ledger["observations"].as_array().into_iter().flatten() {
            if self.workloads.len() == LIMIT {
                self.workloads.pop_front();
                self.omitted += 1;
            }
            self.workloads.push_back(json!({"turn_id": turn, "receipt": entry}));
        }
    }

    pub(super) fn project(mut self, turn: &TurnContext, graph: &mut Value, summary: &mut Value) {
        if let Some(ledger) = turn.extension_data.get::<codex_verification::ledger::Ledger>() {
            let current = ledger.summary();
            self.workloads(&turn.sub_id, &current);
            summary["unresolved_workloads"] = current["unresolved"].clone();
        }
        let mut conflicts = Vec::new();
        for (i, row) in self.workloads.iter_mut().enumerate() {
            for pin in row["receipt"]["files"].as_array_mut().into_iter().flatten() {
                let (Some(path), Some(digest)) = (pin["path"].as_str(), pin["sha256"].as_str()) else { continue };
                let path = normalize_for_native_workdir(path);
                let Some((_, index, observed)) = self.edits.iter().rev().find(|(p, ..)| *p == path) else { continue };
                let matches = observed.as_deref() == Some(digest);
                pin["last_recorded_edit"] = json!({"rollout_item_index":index, "sha256":observed, "matches":matches});
                if !matches && conflicts.last() != Some(&i) {
                    conflicts.push(i);
                }
            }
        }
        summary["workloads"] = json!(self.workloads.len());
        summary["pin_conflicts"] = json!(conflicts);
        summary["run_groups"] = json!(self.runs.len());
        graph["verification"] = json!({
            "scope":SCOPE, "runs":self.runs, "workloads":self.workloads,
            "pin_conflicts":conflicts, "omitted_records":self.omitted,
        });
    }
}
