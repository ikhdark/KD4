//! Inline discovery and detailed contracts for the prototype workflows.

pub(super) const GUIDANCE: &str = r#"- Large JSONL logs: `query_structured`. It and the workflow, evidence and build-sealing helpers are in `/workflows/prototypes`."#;

pub const VERIFY_FEATURE_GUIDANCE: &str = concat!(
    "In Code Mode, call the global helper `await verify_feature({...})` directly, not via resolve_tool or tool_search. ",
    "Read ", exec_reference_locator!(), " at /workflows/prototypes/workload for the execution contract; trace-only verification cannot bind a workload.",
);
const EXECUTION_EVIDENCE_GUIDANCE: &str = concat!(
    "In Code Mode, call the global helper `await execution_evidence({...})` directly, not via resolve_tool or tool_search. ",
    "Read ", exec_reference_locator!(), " at /workflows/prototypes/recorded for the recorded evidence contract.",
);

pub fn evidence_helper_guidance(name: &str) -> Option<&'static str> {
    match name {
        "verify_feature" => Some(VERIFY_FEATURE_GUIDANCE),
        "execution_evidence" => Some(EXECUTION_EVIDENCE_GUIDANCE),
        _ => None,
    }
}
pub(super) fn prototypes() -> serde_json::Value {
    serde_json::json!({
        "query": "await query_structured({paths,format:'jsonl',select:{alias:'/pointer'},filter?,group_by?,measures?,correlate_by?,limit?,after?}) forwards remaining keys under query to inspect_files/query_structured. For accepted filters, measures and limits, use resolve_tool('inspect_files',{operation:'query_structured'}) and read its .section('query_structured') if available. Requires local unrestricted read access. Returns pins:object keyed by source; groups,rows,top:arrays; matched,scanned,pairs,rows_omitted,malformed:numbers. feature_evidence checks delivery of group totals, not field semantics. Use after:result.pins to validate prior prefixes and reduce new records only; pair and aggregate windows reset. Each locator addresses source bytes [byte_start,byte_end); hydrate with read_file or read_tool_output and recheck identity. Older KD4 rollout timing objects can omit modelRequests and toolCalls; guard optional arrays before iteration or .length. Missing evidence is not a measured zero. Derived results never authorize edits.",
        "workflow": "register_workflow(name,{inputs:{key:type},nodes:[{id,deps?,op,args,output:{key:type}}]}); await run_workflow(name,inputs,runId). Types: string,number,boolean,array,object. Ops: read (read_file), query (query_structured), checksum ({path}), verify (verify_feature), project (args as output). Nested args may reference {$ref:['$input',key]} or {$ref:[dependencyId,...propertyKeys]}. Reuse runId with identical inputs for interrupted read-only work, new ID for new work. Receipts in load('workflow:'+name+':workflow:'+runId); state and node revisions track dependency refreshes across resumes, not workspace freshness. Store limits and durability rules apply. No effect replay.",
        "workload": codex_verification::WORKLOAD_CONTRACT,
        "recorded": codex_verification::RECORDED_CONTRACT,
        "verification": "await verify_feature({source,trace,feature,trigger,consumer,expected}) binds a current source file to ordered JSONL runtime observations {source_sha256,feature,id,stage,value}. Use actual branch and downstream consumer observations, unique id per occurrence and scalar expected. Reports indeterminate (incomplete evidence without a trigger), not_exercised, exercised_but_unverified, regressed or verified. Trace producer and run provenance require independent verification. A verify workflow node rejects anything but verified.",
        "workspace": "stage_patch_plan claims are advisory (180 s). Other local sessions sharing the home can see contention. await revert_owned_changes({paths?,turns?,dry_run?}) previews own logged changes by turn ID (default all in repo); inspect conflicts. Only with explicit revert authorization pass dry_run:false to publish through apply_patch_plan; per-file commits, not multi-file atomic. await seal_workspace_build({workdir?}) runs the locked KD4 debug pair build in a fresh private lane; compare pre/post nonignored Git input manifests and inspect sealed, drift_paths and the self-signed receipt. Does not prove signer identity, ignored inputs or transient edits."
    })
}
