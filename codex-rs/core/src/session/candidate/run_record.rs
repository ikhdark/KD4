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

const RECORD_KIND: &str = "runs_of_changes";

pub(in crate::session) async fn record_runs(session: &Session, turn: &TurnContext, ran: &[Ran], gap: Option<&RuntimeGap>) {
    if ran.is_empty() && gap.is_none() {
        return;
    }
    let gap = gap.map(RuntimeGap::record);
    session.record_diagnostic(RECORD_KIND, json!({"turn_id": turn.sub_id, "runs": runs(ran), "gap": gap})).await;
}

/// One row for each run. Its evidence says how it is linked to the files, not which lines it reached.
fn runs(ran: &[Ran]) -> Vec<Value> {
    let mut rows = BTreeMap::<_, Vec<_>>::new();
    for Ran { path, command, started, evidence } in ran {
        let started = started.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        rows.entry((started, command, json!(evidence).to_string())).or_default().push((path, evidence));
    }
    let rows = rows.into_iter().map(|((started, command, _), files)| json!({
        "command": command,
        "started_at_ms": started,
        "evidence": files[0].1,
        // The names from a worker's scope have other separators.
        "files": files.iter().map(|(path, _)| path.components().collect::<PathBuf>()).collect::<Vec<_>>(),
    }));
    rows.collect()
}
