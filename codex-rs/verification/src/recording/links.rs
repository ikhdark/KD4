//! Project launch-to-source and workload joins as independently pageable, raw-locatable rows.

use super::*;

// Large values, including command text and witness bodies, stay at the pinned locator.
fn bounded(value: &Value) -> Option<&str> {
    id(value).filter(|s| s.len() <= 4096)
}

pub(super) fn diagnostic(at: At, thread: &str, payload: &Value, report: &mut Report) {
    for (index, observation) in payload["observations"].as_array().into_iter().flatten().enumerate() {
        if observation["kind"] != "runs_of_changes" {
            continue;
        }
        let data = &observation["data"];
        for (ordinal, run) in data["runs"].as_array().into_iter().flatten().enumerate() {
            let pointer = format!("/payload/observations/{index}/data/runs/{ordinal}");
            let occurrence = &run["occurrence"];
            let launch = bounded(&occurrence["domain"])
                .and_then(|_| serde_json::from_value::<crate::runs::Occurrence>(occurrence.clone()).ok());
            for (i, file) in run["files"].as_array().into_iter().flatten().enumerate() {
                let revision = &run["revisions"][i];
                let failure = &run["failure"];
                report.run_links.push(at.row(json!({
                    "kind":"source", "pointer":pointer, "file_index":i,
                    "thread":thread, "turn":bounded(&data["turn_id"]),
                    "launch_thread":bounded(&run["thread_id"]), "call_id":bounded(&run["call_id"]),
                    "occurrence":launch, "case_sha256":sha(&run["case_sha256"]),
                    "started_at_ms":run["started_at_ms"].as_u64(),
                    "observed_at_ms":run["observed_at_ms"].as_u64(),
                    "evidence":bounded(&run["evidence"]), "covered":run["covered"].as_bool(),
                    "failure":bounded(&failure["kind"]), "failure_code":failure["code"].as_i64(),
                    "file":bounded(file), "source_sha256":sha(&revision["source_sha256"]),
                    "deleted":revision.get("source_sha256").map(Value::is_null),
                    "layout_origin":sha(&revision["layout_origin"]), "linked_path":bounded(&revision["linked_path"]),
                })));
            }
        }
    }
}

pub(super) fn terminal(at: At, thread: &str, turn: &str, timing: &Value, facts: &mut Value, report: &mut Report) {
    let evidence = &timing["measurementEvidence"];
    let ledger = &evidence["turnReview"]["behavioralEvidence"];
    if !ledger.is_object() {
        return;
    }
    let owner = &evidence["causalIdentity"];
    if thread.is_empty() || owner["session"] != thread || owner["turn"] != turn {
        report.gap(at, "unbound_behavioral_evidence", turn);
        return;
    }
    const POINTER: &str = "/payload/timing/measurementEvidence/turnReview/behavioralEvidence";
    let mut counts = json!({"pointer":POINTER});
    for name in ["pending", "interrupted", "unresolved", "interrupted_builds", "interrupted_recipes", "interrupted_features"] {
        if let Some(count) = ledger[name].as_u64() {
            counts[name] = count.into();
        }
    }
    facts["behavioral_evidence"] = counts;
    for (i, record) in ledger["observations"].as_array().into_iter().flatten().enumerate() {
        let base = format!("{POINTER}/observations/{i}");
        // The receipt call settles a workload; only its cases name actual launches.
        report.run_links.push(at.row(json!({
            "kind":"workload", "pointer":base, "thread":thread, "turn":turn,
            "receipt_call_id":bounded(&record["call_id"]), "status":bounded(&record["status"]),
            "executions":record["executions"].as_u64(), "gaps":record["gaps"].as_u64(),
            "file_count":record["file_count"].as_u64(), "witness_count":record["witness_count"].as_u64(),
            "cases_retained":record["cases"].as_array().map(Vec::len),
        })));
        for (n, file) in record["files"].as_array().into_iter().flatten().enumerate() {
            report.run_links.push(at.row(json!({
                "kind":"input", "pointer":format!("{base}/files/{n}"), "thread":thread, "turn":turn,
                "receipt_call_id":bounded(&record["call_id"]), "file":bounded(&file["path"]),
                "source_sha256":sha(&file["sha256"]),
            })));
        }
        for (field, kind) in [("cases", "case"), ("witnesses", "witness")] {
            for (n, row) in record[field].as_array().into_iter().flatten().enumerate() {
                report.run_links.push(at.row(json!({
                    "kind":kind, "pointer":format!("{base}/{field}/{n}"), "thread":thread, "turn":turn,
                    "receipt_call_id":bounded(&record["call_id"]), "launch_thread":thread,
                    "call_id":bounded(&row["call_id"]), "case_id":bounded(&row["id"]), "run":row["run"].as_u64(),
                    "exit_code":row["exit_code"].as_i64(), "expected_exit":row["expected_exit"].as_i64(),
                    "matched":row["matched"].as_bool(), "stdout_sha256":sha(&row["stdout_sha256"]),
                    "consumer_observed":row["consumer_observed"].as_bool(),
                })));
            }
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Join {
    Native,
    Unkeyed,
    CommandNotInPopulation,
    AmbiguousCommand,
    IncompleteCommand,
    DifferentTurn,
    Joined,
}

/// Populate only after all selected workers have finished. Never choose between
/// duplicate call identities or infer one from a historical timestamp or name.
pub(in crate::recording) fn join_run_links(commands: &[Value], links: &mut [Value]) {
    if links.is_empty() {
        return;
    }
    let mut launches = BTreeMap::new();
    for command in commands {
        if let (Some(thread), Some(call)) = (id(&command["thread"]), id(&command["call_id"])) {
            register_evidence(&mut launches, (thread, call), command);
        }
    }
    for row in links {
        if matches!(key(&row["kind"]), "workload" | "input") {
            continue;
        }
        let identity = id(&row["launch_thread"]).zip(id(&row["call_id"]));
        let result = match identity.map(|key| launches.get(&key)) {
            None if row["occurrence"].is_object() && row["launch_thread"].is_null() && row["call_id"].is_null() => Join::Native,
            None => Join::Unkeyed,
            Some(None) => Join::CommandNotInPopulation,
            Some(Some(EvidenceSlot::Ambiguous)) => Join::AmbiguousCommand,
            Some(Some(EvidenceSlot::Unique(command))) => {
                if command["complete"] != true {
                    Join::IncompleteCommand
                } else if row["kind"] != "source" && row["turn"] != command["turn"] {
                    Join::DifferentTurn
                } else {
                    let mut joined = fields(command, &[
                        "source", "line", "start_line", "receipt_line", "exit_code", "failure",
                    ]);
                    joined["turn"] = json!(bounded(&command["turn"]));
                    joined["id"] = json!(bounded(&command["id"]));
                    row["command"] = joined;
                    Join::Joined
                }
            }
        };
        row["join"] = json!(result);
    }
}
