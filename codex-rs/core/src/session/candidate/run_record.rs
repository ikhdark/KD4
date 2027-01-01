//! Owns the record of which run covered which changed file when an answer was assessed. A gap is told
//! to the user, while a check that found none leaves only this to audit.

use super::RuntimeGap;
use super::Session;
use super::TurnContext;
use codex_verification::runs::Ran;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::SystemTime;

use super::RUNS_OF_CHANGES as RECORD_KIND;

pub(in crate::session) async fn record_runs(session: &Session, turn: &TurnContext, ran: &[Ran], gap: Option<&RuntimeGap>) {
    if ran.is_empty() && gap.is_none() {
        return;
    }
    let gap = gap.map(RuntimeGap::record);
    session.record_diagnostic(RECORD_KIND, json!({"turn_id": turn.sub_id, "runs": runs(ran), "gap": gap})).await;
}

/// Separate launches, subprocesses and visits even if the command and timestamp coincide.
/// A launch can link some files by compilation and others by loading them.
fn runs(ran: &[Ran]) -> Vec<Value> {
    let mut rows = BTreeMap::<_, Vec<_>>::new();
    for run in ran {
        rows.entry((run.order(), run.evidence, run.failure)).or_default().push(run);
    }
    let millis = |time: SystemTime| time.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    rows.into_values().map(|files| {
        let run = files[0];
        let (thread, call) = run.owner().unzip();
        json!({
            "command": run.command,
            "started_at_ms": millis(run.started),
            "observed_at_ms": millis(run.observed),
            "occurrence": run.occurrence,
            "thread_id": thread,
            "call_id": call,
            "case_sha256": run.case_sha256,
            "evidence": run.evidence,
            "covered": run.covers(),
            "failure": run.failure,
            // Keep legacy path lists, with revision bindings at the same indices.
            "files": files.iter().map(|run| run.path.components().collect::<PathBuf>()).collect::<Vec<_>>(),
            "revisions": files.iter().map(|run| json!({
                "source_sha256":run.source_sha256, "layout_origin":run.layout_origin,
                "linked_path":run.linked_path,
            })).collect::<Vec<_>>(),
        })
    }).collect()
}
