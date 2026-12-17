//! Compose the stable exec description and reference index. Keep each topic's
//! inline guidance and detailed workflow contracts in the same module.

mod batches;
mod cell;
mod edits;
mod output;
mod processes;
mod sources;
mod tools;

/// The compatibility locator indexes executable helpers and native contracts.
pub const EXEC_REFERENCE_LOCATOR: &str = "context:exec-reference";

pub fn exec_helper_index() -> String {
    static INDEX: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    INDEX.get_or_init(build_exec_helper_index).clone()
}

fn build_exec_helper_index() -> String {
    let index = serde_json::json!({
        "kind": "exec_helper_index",
        "schema_version": 1,
        "availability": "Helpers use the cell's currently admitted tools. This index grants no permission.",
        "tool_discovery": "Resolve the advertised group name and pass {operation, arguments} to the callable. Use its .description or .section(name) for the current native contract.",
        "workflows": {
            "retained_output": output::retained_output(),
            "source_evidence": sources::source_evidence(),
            "file_workflows": edits::file_workflows(),
            "processes": processes::processes(),
            "declared_workflows": cell::declared_workflows(),
            "projections": output::projections(),
            "engineering": output::engineering(),
            "source_operations": batches::source_operations(),
            "batch_workflows": batches::batch_workflows(),
            "cell_state": cell::cell_state(),
            "prototypes": {
                "query": "await query_structured({paths,format,select,...}) forwards remaining keys under query to inspect_files/query_structured. See resolve_tool('inspect_files').description. Returns pins:object keyed by source; groups,rows,top:arrays; matched,scanned,pairs,rows_omitted,malformed:numbers. feature_evidence checks delivery of group totals, not field semantics. Use after:result.pins to validate prior prefixes and reduce new records only; pair and aggregate windows reset. Each locator addresses source bytes [byte_start,byte_end); hydrate with read_file or read_tool_output and recheck identity. Derived results never authorize edits.",
                "workflow": "register_workflow(name,{inputs:{key:type},nodes:[{id,deps?,op,args,output:{key:type}}]}); await run_workflow(name,inputs,runId). Types: string,number,boolean,array,object. Ops: read (read_file), query (query_structured), checksum ({path}), verify (verify_feature), project (args as output). Nested args may reference {$ref:['$input',key]} or {$ref:[dependencyId,...propertyKeys]}. Reuse runId with identical inputs for interrupted read-only work, new ID for new work. Receipts in load('workflow:'+name+':workflow:'+runId); store limits and durability rules apply. No effect replay.",
                "verification": "await verify_feature({source,trace,feature,trigger,consumer,expected}) binds a current source file to ordered JSONL runtime observations {source_sha256,feature,id,stage,value}. Use actual branch and downstream consumer observations, unique id per occurrence and scalar expected. Reports not_exercised, exercised_but_unverified, regressed or verified. Trace producer and run provenance require independent verification. A verify workflow node rejects anything but verified.",
                "workspace": "stage_patch_plan claims are advisory (180 s). Other local sessions sharing the home can see contention. await revert_owned_changes({paths?,turns?,dry_run?}) previews own logged changes by turn ID (default all in repo); inspect conflicts. Only with explicit revert authorization pass dry_run:false to publish through apply_patch_plan; per-file commits, not multi-file atomic. await seal_workspace_build({workdir?}) runs the locked KD4 debug pair build in a fresh private lane; compare pre/post nonignored Git input manifests and inspect sealed, drift_paths and the self-signed receipt. Does not prove signer identity, ignored inputs or transient edits."
            },
        }
    });
    format!("{index:#}\n")
}

pub fn build_exec_tool_description(
    has_nested_exec_command: bool,
    direct_only_tool_names: &[String],
) -> String {
    let (example, lifecycle) = processes::guidance(has_nested_exec_command);
    // Preserve the prompt prefix and separators across source-only section moves.
    let mut description = [
        cell::LANGUAGE,
        &format!("- {example} {}", cell::FIRST_STEPS),
        cell::DELIVERY,
        sources::PATHS,
        edits::PUBLICATION,
        &format!("{lifecycle}{}", cell::SETTLEMENT),
        cell::FAILURES,
        output::LIMITS,
        cell::STATE,
        tools::DISCOVERY,
        "",
        tools::HELPERS,
        edits::RECIPES,
        output::RECOVERY,
        sources::READS,
        processes::COLLECTION,
        sources::GUIDANCE,
        "- Large logs: await query_structured({paths,format:'jsonl',select:{alias:'/pointer'},filter?,group_by?,measures?,correlate_by?,limit?,after?}). See context:exec-reference /workflows/prototypes for query, register_workflow/run_workflow, verify_feature, revert_owned_changes and seal_workspace_build.",
    ]
    .join("\n");
    tools::append_contracts(&mut description, direct_only_tool_names);
    description
}

pub fn build_wait_tool_description() -> &'static str {
    processes::WAIT
}
