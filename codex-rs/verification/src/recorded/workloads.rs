//! Derive outcome-stratified representatives without treating a recording as
//! command authority. When settings or exact stream identity are missing,
//! keep each observation separate instead of assuming equivalence.
use super::*;
use std::collections::BTreeMap;

pub(super) fn derive(population: &Value) -> (Value, Value) {
    let mut groups = BTreeMap::new();
    let mut by_request = BTreeMap::<_, Vec<_>>::new();
    let mut missing = 0usize;
    let mut check_only = 0usize;
    let mut selected = 0usize;
    let mut incomplete = 0usize;
    let mut without_program_exit = 0usize;
    for (i, request) in population["requests"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        if let Some(key) = identity(request) {
            by_request.entry(key).or_default().push(i);
        }
    }
    let mut workloads = Vec::<Value>::new();
    for (index, row) in population["commands"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let (Some(program), Some(args)) = (row["program"].as_str(), row["args"].as_array()) else {
            incomplete += 1;
            continue;
        };
        let Some(argv) = args
            .iter()
            .map(|s| s.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
        else {
            incomplete += 1;
            continue;
        };
        if row["complete"] != true || !row["cwd"].is_string() {
            incomplete += 1;
            continue;
        }
        if row["program_exit_observed"] != true {
            without_program_exit += 1;
            continue;
        }
        if crate::assurance::check_only(program, &argv) {
            check_only += 1;
            continue;
        }
        selected += 1;
        let refs = identity(row).and_then(|id| by_request.get(&id));
        let request = refs.and_then(|indices| match indices.as_slice() {
            [i] => Some(&population["requests"][*i]),
            _ => None,
        });
        let prep = request.map(|r| &r["preparation"]).unwrap_or(&Value::Null);
        let exact = row["stdout_sha256"].is_string() && row["stderr_sha256"].is_string();
        let known = exact
            && prep["build"].is_object()
            && prep["runtime_identity"]["turn_settings_v1"].is_string()
            && row["prepared"]["input_state_complete"] == true
            && row["prepared"]["configuration_sha256"].is_string()
            && row["prepared"]["observed_input_sha256"].is_string()
            && row["prepared"]["observed_state_sha256"].is_string();
        let argv_digest = hex::encode(Sha256::digest(row["args"].to_string()));
        if known {
            let key = hex::encode(Sha256::digest(
                json!([
                    row["source"],
                    row["thread"],
                    row["turn"],
                    program,
                    argv_digest,
                    row["cwd"],
                    prep["build"],
                    prep["runtime_identity"],
                    row["prepared"]["observed_input_sha256"],
                    row["prepared"]["observed_state_sha256"],
                    row["prepared"]["configuration_sha256"],
                    row["exit_code"],
                    row["stdout_sha256"],
                    row["stderr_sha256"]
                ])
                .to_string(),
            ));
            if let Some(&existing) = groups.get(&key) {
                let entry: &mut Value = &mut workloads[existing];
                entry["occurrences"] = (entry["occurrences"].as_u64().unwrap_or(1) + 1).into();
                continue;
            }
            groups.insert(key, workloads.len());
        } else {
            missing += 1;
        }
        workloads.push(
            json!({"command_index":index,"source":row["source"],"line":row["line"],"id":row["id"],
            "thread":row["thread"],"turn":row["turn"],"request_indices":refs,"program":program,
            "cwd":row["cwd"],"args_sha256":argv_digest,"exit_code":row["exit_code"],
            "stdout_sha256":row["stdout_sha256"],"stderr_sha256":row["stderr_sha256"],
            "exact_streams":exact,"grouping_identity_complete":known,"occurrences":1}),
        );
    }
    let summary = json!({"eligible":selected,"check_or_wrapper":check_only,"incomplete":incomplete,
        "without_program_exit":without_program_exit,
        "without_grouping_identity":missing,"representatives":workloads.len(),
        "basis":"Only fully identified equal observations can share a representative. Inspect command and request indices before supplying independently authorized literal cases."});
    (summary, Value::Array(workloads))
}

fn identity(row: &Value) -> Option<(u64, &str, &str, &str)> {
    Some((
        row["source"].as_u64()?,
        row["thread"].as_str()?,
        row["turn"].as_str()?,
        row["sampling_request_id"].as_str()?,
    ))
}
