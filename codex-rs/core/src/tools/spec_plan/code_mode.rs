//! The Code Mode control tools of a session with their exec description.

mod eager_contract;

use std::collections::HashMap;
use crate::agent::task_capabilities::TypedToolClass;
use crate::session::turn_context::TurnContext;
use crate::tools::code_mode::execute_spec::create_code_mode_tool;
use crate::tools::handlers::CodeModeExecuteHandler;
use crate::tools::handlers::CodeModeWaitHandler;
use crate::tools::handlers::multi_agents_v2::SEND_MESSAGE_TOOL;
use crate::tools::handlers::native_tools::AGENT_TASK;
use crate::tools::handlers::native_tools::AGENT_TEAM;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::RegisteredTool;
use crate::tools::registry::ToolExposure;
use codex_protocol::protocol::SessionSource;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use std::sync::Arc;

use super::CoreToolPlanContext;
use super::PlannedTools;
use eager_contract::EagerBuiltin;
use eager_contract::shorten_eager_contract;

const NATIVE_LINE_HISTORY: &str = concat!(
    "- For line history, use one `inspect_git` operation `blame` with `ranges: [{path,start,end}, ...]` per batch. ",
    "Lines are one-based, inclusive and those of the working tree. ",
    "Check history_complete and individual rows for gaps. ",
    "A row's commits hold commit_oid, date, subject and hunks: one diff string, absent when over budget; `commits: [commit_oid]` gets it if hunk_bytes is at most 131072.",
);
const NATIVE_GIT_DIFF: &str = concat!(
    "- For changes use `inspect_git` operation `diff`: {} for everything since HEAD with untracked files, {base} for a branch or commit, {base, head} for two; `comparison`: `unstaged` or `staged` for one part. ",
    "Optional paths. Check files_truncated and patch_truncated on the result, not on file records.",
);
/// Most recorded searches look for one identifier, so this stands where the model picks a search.
const NATIVE_CODE_GRAPH: &str = concat!(
    "- For the uses of an identifier, ask the code graph rather than searching text: ",
    r#"`await tools.inspect_code({operation:"usages", arguments:{symbols:["Store::open","retry_limit"]}})`. "#,
    "One call returns each declaration with its members, every use by file, role and enclosing symbol, implementations, and the callers above them, from the live working tree (Rust, TypeScript, JavaScript, Python, PowerShell). ",
    "Check not_found, the omitted counts and scope.complete. Other operations: ",
    "`outline` {paths} lists what files or folders declare, {query} finds code by what it does; ",
    "`impact` {} shows what your current change reaches and uses it broke, {symbols} what a planned one would; ",
    "`paths` {to, from?} how execution gets there; ",
    "`flow` {path, line, variable?, direction} where a value comes from or goes, across calls; ",
    "`dependencies`, `unused`, and `runs` for coverage and stack traces. ",
    r#"Contracts: resolve_tool("inspect_code",{operation}). Use search_files for text, strings, comments and other languages."#,
);
const NATIVE_ARCHITECTURE: &str = concat!(
    "- For packages instead of files use `inspect_architecture` rather than parsing manifests: `survey` (layers, cycles, duplicate versions, unnamed dependencies), ",
    "`dependency` (who uses a published package and what leaves with it), `impact` (what takes in a change to a file) or `compare` (what the current changes do to the architecture).",
);
const COMMAND_LINE_HISTORY: &str = concat!(
    "- For line history, use `git log -L <start>,<end>:<path>`. ",
    "Without a revision the lines may be those of the working tree; with one they are those of that commit. Repeat -L for additional ranges.",
);
const PATCH_TOOL_UNAVAILABLE: &str = "Native apply_patch is unavailable in this session.";
const LIST_FILES_BRIEF: &str = r#"- List a folder: `await tools.inspect_files({operation:"list", arguments:{path:"src", max_entries:20}})`."#;
const LIST_FILES: &str =
    r#"- `await tools.inspect_files({operation:"list", arguments:{path, include?, exclude_directories?, include_hidden?, include_ignored?, max_depth?, max_entries?}})`: include and exclude_directories are arrays of case-sensitive patterns such as `*.rs` or `src/**/*.rs`, never booleans. Lists the whole tree; respects .gitignore inside Git repositories and skips hidden directories unless include_ignored/include_hidden. Returns `{entries:[{path,kind,metadata:{size,modified_at_ms,...}}], summary:{files,directories,file_bytes,skipped}, truncated, complete}`; check completeness and per-path errors, and print only what you need. For other options, resolve_tool("inspect_files") gives the full contract."#;
const LAZY_TOOLS_HEADING: &str =
    "Other built-in nested tools (lazy contracts; resolve_tool(name) and call in the same cell):";
const CELL_COORDINATION_HEADING: &str = "Agent coordination that a cell runs as well, with the same arguments as at top level:";
const CELL_COORDINATION_USE: &str = concat!(
    "A top-level call uses a whole model request. ",
    "Put a lookup, publication, verdict or message in the cell that does your next work, and read several tasks in one cell. ",
    "Call the top-level form only when nothing else is ready.",
);
const WORKER_CAPABILITIES: &str =
    "Worker capabilities: use native read/search to independently confirm findings. Worker commands and owned process tools follow inherited permissions and validation policy. Commands are not confined to the assignment's write scope, and read-only assignments must stay read-only. External tools remain unavailable. Scoped apply_patch requires a typed writable assignment. Root-owned integration/delegation/acceptance restrictions remain in force. If permitted tools cannot finish the assignment, preserve useful results and report the exact blocked/unverified remainder; a blocked operation is not completion.\n\n";

const LAZY_MANAGE_PROCESS: &str =
    "manage_process (interact with one owned process, or wait for checkout builds and edits)";
const LAZY_TOOL_SEARCH: &str = "tool_search (ranked discovery of deferred capabilities)";
const LAZY_UPDATE_PLAN: &str = concat!(
    "update_plan (checklist: create it with {plan:[{step,status,under?},...]}, where under is the index of the phase that a part belongs to; change it with set_plan_status or advance_plan_step; ",
    "break a step down or add found work with {expected_revision,add:[{step,under?},...]}; set a step that cannot go on [index,\"blocked\",reason]; ",
    r#"before replacing it or for anything else read resolve_tool("update_plan").description)"#,
);

const SEARCH_FILES: &str = concat!(
    r#"- `await search_files(pattern, {path?, glob?, fixed?, ignore_case?, result?, hidden?, no_ignore?})`: ripgrep over files below path. "#,
    r#"Returns `{files:[{path,count,lines?,source?,hydration?}],match_count,complete,errors?,hint?}`; match_count counts matching lines. "#,
    "A string is a regex unless fixed:true; an array of 1–64 literals shares one scan. ",
    r#"Set one result for anything but {line,text} previews: "files" (paths only), "count" (totals, no files), "context" (source around hits), "enclosing" (also enclosing items), or "excerpts" for long lines. "#,
    "Previews use max_per_file (default 10), source uses context_lines (default 3). ",
    "Excerpts use match_context (1–1000 characters per side, default 80); check match_excerpts.omitted. ",
    "Never script this with a pattern like `/.{0,N}(?:a|b)/`, which retries every width at every character and can take a minute on a bundle; in a script match the terms alone and slice around `match.index`. ",
    "Check complete before treating a miss as absence. ",
    "Paging and every option: `search_files` and `search_files_paging` under /workflows/source_evidence in ",
);
const SEARCH_FILES_UNAVAILABLE: &str =
    "Native file search is unavailable. Use read_file search selectors for known files.";

fn build_code_mode_executors(
    turn_context: &TurnContext,
    scoped_read_only_assignment: bool,
    executors: &[RegisteredTool],
) -> Result<Vec<Arc<dyn CoreToolRuntime>>, String> {
    let mut code_mode_nested_tool_specs = Vec::new();
    let mut deferred_code_mode_nested_tool_specs = Vec::new();
    let mut eager_nested_tool_definitions = Vec::new();
    let read_task_eager_only = scoped_read_only_assignment;
    let mut has_native_exec_command = false;
    let mut has_native_apply_patch = false;
    let mut has_nested_list_files = false;
    let mut has_nested_file_search = false;
    let mut has_line_history = false;
    let mut has_git_diff = false;
    let mut has_code_graph = false;
    let mut has_architecture = false;
    let mut lazy_builtin_tool_names = Vec::new();
    let mut cell_coordination = Vec::new();
    let mut canonical_input_schemas = HashMap::new();
    let mut effective_contract_revisions = HashMap::new();
    let mut phases = crate::StartupPhaseLog::start("router_code_mode");
    warm_tool_contract_hashes(executors);
    phases.mark("contract_hashes");
    for executor in executors {
        let exposure = executor.exposure();
        match exposure {
            ToolExposure::DirectModelOnly | ToolExposure::Hidden => continue,
            ToolExposure::Deferred | ToolExposure::Direct => {}
        }

        let spec = executor.spec().clone();
        if let Some(schema) = executor.effective_input_schema() {
            let mut schema = schema.clone();
            // Only the lazy contract renderer reads this. Validators and direct
            // specs keep the schema without it.
            let results = executor.runtime().operation_results();
            if !results.is_empty() && schema.is_object() {
                schema[codex_code_mode::ToolDefinition::OPERATION_RESULTS_KEY] = serde_json::json!(results);
            }
            canonical_input_schemas.insert(executor.tool_name().clone(), schema);
        }
        effective_contract_revisions.insert(
            executor.tool_name().clone(),
            executor.effective_contract_revision().to_owned(),
        );
        // An external tool can use a built-in name when the native runtime
        // is absent. Its own contract must not advertise native capabilities.
        let native_name = executor.native_name();
        let eager = match native_name {
            Some("exec_command") => Some(EagerBuiltin::ExecCommand),
            Some("apply_patch") => Some(EagerBuiltin::ApplyPatch),
            Some("read_file") => Some(EagerBuiltin::ReadFile),
            Some("read_tool_output") => Some(EagerBuiltin::ReadToolOutput),
            _ => None,
        };
        has_native_exec_command |= matches!(eager, Some(EagerBuiltin::ExecCommand));
        has_native_apply_patch |= matches!(eager, Some(EagerBuiltin::ApplyPatch));
        if native_name == Some("inspect_files") {
            let routes = executor.runtime().operation_routes();
            has_nested_list_files |= routes.contains_key("list");
            has_nested_file_search |= routes.get("search") == Some(&ToolName::plain("file_search"));
        }
        if native_name == Some("inspect_code") {
            has_code_graph |= executor.runtime().operation_routes().contains_key("usages");
        }
        if native_name == Some("inspect_git") {
            let routes = executor.runtime().operation_routes();
            has_line_history |= routes.get("blame") == Some(&ToolName::plain("git_blame"));
            has_git_diff |= routes.get("diff") == Some(&ToolName::plain("git_diff"));
        }

        has_architecture |= native_name == Some("inspect_architecture");

        if exposure == ToolExposure::Deferred {
            deferred_code_mode_nested_tool_specs.push(spec);
        } else {
            // Keep frequently used built-in contracts eager to avoid discovery
            // round trips for execution, recovery and editing. MCP,
            // plugin, extension, and other dynamic-external tools remain discoverable at runtime but
            // keep their schemas lazy to avoid rebuilding the prompt around
            // an external inventory that can change between turns.
            if let Some(kind) = eager
                && let Some(mut definition) = codex_tools::code_mode_tool_definition_for_spec(&spec)
            {
                // Detailed result contracts are available through resolve_tool.
                // Eager descriptions retain lifecycle/recovery semantics; do not
                // replay the large transport union on every model generation.
                // Command results get one compact named shape instead: with an
                // `unknown` result, cells reconstruct these fields every turn.
                let is_read = shorten_eager_contract(kind, &mut definition);
                if read_task_eager_only && !is_read {
                    // Advertise the name, not the full eager contract. Keep
                    // registration and authoritative deferred resolution unchanged.
                    lazy_builtin_tool_names.push(definition.name.to_string());
                } else {
                    eager_nested_tool_definitions.push(definition);
                }
            } else if let Some(name @ (AGENT_TASK | AGENT_TEAM | SEND_MESSAGE_TOOL)) = native_name {
                let operations = executor.runtime().operation_routes().into_keys().collect::<Vec<_>>();
                cell_coordination.push(if operations.is_empty() {
                    format!("`tools.{name}`")
                } else {
                    format!("`tools.{name}` ({})", operations.join(", "))
                });
            } else if let Some(name) = native_name {
                // Callable, but otherwise named nowhere the model can see.
                lazy_builtin_tool_names.push(name.to_owned());
            }
            code_mode_nested_tool_specs.push(spec);
        }
    }

    phases.mark("code_mode_specs");
    let mut eager_nested_tool_descriptions = if eager_nested_tool_definitions.is_empty() {
        Vec::new()
    } else {
        vec![codex_code_mode::render_code_mode_tool_bundle(
            &eager_nested_tool_definitions,
        )]
    };
    if has_line_history {
        eager_nested_tool_descriptions.push(NATIVE_LINE_HISTORY.to_owned());
    } else if has_native_exec_command {
        eager_nested_tool_descriptions.push(COMMAND_LINE_HISTORY.to_owned());
    }
    if has_git_diff {
        eager_nested_tool_descriptions.push(NATIVE_GIT_DIFF.to_owned());
    }
    if has_architecture {
        eager_nested_tool_descriptions.push(NATIVE_ARCHITECTURE.to_owned());
    }
    if !has_native_apply_patch {
        eager_nested_tool_descriptions.push(PATCH_TOOL_UNAVAILABLE.to_string());
    }
    if has_nested_list_files {
        eager_nested_tool_descriptions.push(if read_task_eager_only {
            LIST_FILES_BRIEF.to_owned()
        } else {
            LIST_FILES.to_owned()
        });
    }
    if has_code_graph {
        eager_nested_tool_descriptions.push(NATIVE_CODE_GRAPH.to_owned());
    }
    // Derive availability from the same admitted group used by resolve_tool,
    // not installation layout, PATH or a sibling inspect_files operation.
    eager_nested_tool_descriptions.push(if has_nested_file_search {
        format!("{SEARCH_FILES}`{}`.", codex_code_mode::EXEC_REFERENCE_LOCATOR)
    } else {
        SEARCH_FILES_UNAVAILABLE.to_owned()
    });
    if !lazy_builtin_tool_names.is_empty() {
        // Names only: built-ins keep this line stable when external inventories change.
        lazy_builtin_tool_names.sort();
        lazy_builtin_tool_names.dedup();
        let proposal = if !turn_context.session_source.is_non_root_agent()
            && lazy_builtin_tool_names.iter().any(|name| name == "update_plan")
        {
            codex_tools::builtin_specs::PROPOSAL_HANDOFF
        } else {
            ""
        };
        eager_nested_tool_descriptions.push(format!(
            "{LAZY_TOOLS_HEADING} {}.{proposal}",
            lazy_builtin_tool_names
                .iter()
                .map(|name| match name.as_str() {
                    "manage_process" => LAZY_MANAGE_PROCESS,
                    "tool_search" => LAZY_TOOL_SEARCH,
                    "update_plan" => LAZY_UPDATE_PLAN,
                    name => name,
                })
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !cell_coordination.is_empty() {
        cell_coordination.sort();
        eager_nested_tool_descriptions.push(format!(
            "{CELL_COORDINATION_HEADING} {}. {CELL_COORDINATION_USE}", cell_coordination.join(", "),
        ));
    }
    let mut code_mode_tool = create_code_mode_tool(
        codex_code_mode::ExecCapabilities {
            commands: has_native_exec_command,
            patch: has_native_apply_patch,
        },
        &eager_nested_tool_descriptions,
    );
    if matches!(turn_context.session_source, SessionSource::SubAgent(_))
        && let ToolSpec::Freeform(tool) = &mut code_mode_tool
    {
        tool.description.insert_str(0, WORKER_CAPABILITIES);
    }
    phases.mark("exec_description");
    let mut result: Vec<Arc<dyn CoreToolRuntime>> = vec![Arc::new(CodeModeExecuteHandler::new_with_input_schemas(
        code_mode_tool,
        scoped_read_only_assignment,
        code_mode_nested_tool_specs,
        deferred_code_mode_nested_tool_specs,
        canonical_input_schemas,
        effective_contract_revisions,
        executors,
    ))];
    phases.mark("nested_catalog");
    result.push(Arc::new(CodeModeWaitHandler));
    Ok(result)
}

pub(super) fn prepend_code_mode_executors(
    context: &CoreToolPlanContext<'_>,
    planned_tools: &mut PlannedTools,
) -> Result<(), String> {
    let turn_context = context.step_context.turn.as_ref();
    let code_mode_executors = build_code_mode_executors(
        turn_context,
        context.exposure_identity.scoped_read_only_assignment,
        planned_tools.runtimes(),
    )?;
    // `exec` and `wait` are the model's entry to every ordinary tool, so they
    // are core-owned top-level controls rather than nested tools.
    planned_tools.runtimes.splice(
        0..0,
        code_mode_executors.into_iter().map(|runtime| {
            RegisteredTool::with_exposure(
                runtime,
                ToolExposure::DirectModelOnly,
                TypedToolClass::CodeModeControl,
            )
        }),
    );
    Ok(())
}

/// The request manifest and the nested catalog need both hashes of every tool, and
/// each one serializes that tool's whole contract: the slowest step of a router build.
pub(super) fn warm_tool_contract_hashes(executors: &[RegisteredTool]) {
    let threads = std::thread::available_parallelism().map_or(1, usize::from).min(8);
    std::thread::scope(|scope| {
        for chunk in executors.chunks(executors.len().div_ceil(threads).max(1)) {
            scope.spawn(move || {
                for executor in chunk {
                    executor.effective_contract_revision();
                    executor.canonical_spec_sha256();
                }
            });
        }
    });
}
