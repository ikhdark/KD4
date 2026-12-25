//! The Code Mode control tools of a session with their exec description.

mod eager_contract;

use std::collections::HashMap;
use crate::agent::task_capabilities::TypedToolClass;
use crate::session::turn_context::TurnContext;
use crate::tools::code_mode::execute_spec::create_code_mode_tool;
use crate::tools::handlers::CodeModeExecuteHandler;
use crate::tools::handlers::CodeModeWaitHandler;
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

fn build_code_mode_executors(
    turn_context: &TurnContext,
    scoped_read_only_assignment: bool,
    executors: &[RegisteredTool],
) -> Result<Vec<Arc<dyn CoreToolRuntime>>, String> {
    let mut code_mode_nested_tool_specs = Vec::new();
    let mut deferred_code_mode_nested_tool_specs = Vec::new();
    let mut eager_nested_tool_definitions = Vec::new();
    let read_task_eager_only = scoped_read_only_assignment;
    let mut direct_only_tool_names = Vec::new();
    let mut has_native_exec_command = false;
    let mut has_native_apply_patch = false;
    let mut has_nested_list_files = false;
    let mut has_nested_file_search = false;
    let mut lazy_builtin_tool_names = Vec::new();
    let mut canonical_input_schemas = HashMap::new();
    let mut effective_contract_revisions = HashMap::new();
    let mut phases = crate::StartupPhaseLog::start("router_code_mode");
    warm_tool_contract_hashes(executors);
    phases.mark("contract_hashes");
    for executor in executors {
        let exposure = executor.exposure();
        match exposure {
            ToolExposure::DirectModelOnly => {
                direct_only_tool_names.push(executor.tool_name().to_string());
                continue;
            }
            ToolExposure::Hidden => continue,
            ToolExposure::Deferred | ToolExposure::Direct => {}
        }

        let mut spec = executor.spec().clone();
        if let Some(schema) = executor.effective_input_schema() {
            canonical_input_schemas.insert(executor.tool_name().clone(), schema.clone());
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
            Some("update_plan") => Some(EagerBuiltin::UpdatePlan),
            _ => None,
        };
        has_native_exec_command |= matches!(eager, Some(EagerBuiltin::ExecCommand));
        has_native_apply_patch |= matches!(eager, Some(EagerBuiltin::ApplyPatch));
        if native_name == Some("inspect_files") {
            let routes = executor.runtime().operation_routes();
            has_nested_list_files |= routes.contains_key("list");
            has_nested_file_search |= routes.get("search") == Some(&ToolName::plain("file_search"));
        }
        if matches!(eager, Some(EagerBuiltin::ReadFile))
            && let ToolSpec::Function(tool) = &mut spec
            && let Some(properties) = &mut tool.parameters.properties
        {
            properties.remove("force_fresh");
            if let Some(properties) = canonical_input_schemas
                .get_mut(executor.tool_name())
                .and_then(|schema| schema.get_mut("properties"))
                .and_then(serde_json::Value::as_object_mut)
            {
                properties.remove("force_fresh");
            }
        }

        if exposure == ToolExposure::Deferred {
            deferred_code_mode_nested_tool_specs.push(spec);
        } else {
            // Keep frequently used built-in contracts eager to avoid discovery
            // round trips for execution, recovery, editing, and planning. MCP,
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
            } else if let Some(name) = native_name {
                // Callable, but otherwise named nowhere the model can see.
                lazy_builtin_tool_names.push(name.to_owned());
            }
            code_mode_nested_tool_specs.push(spec);
        }
    }

    phases.mark("code_mode_specs");
    direct_only_tool_names.sort();
    direct_only_tool_names.dedup();
    let mut eager_nested_tool_descriptions = if eager_nested_tool_definitions.is_empty() {
        Vec::new()
    } else {
        vec![codex_code_mode::render_code_mode_tool_bundle(
            &eager_nested_tool_definitions,
        )]
    };
    if !has_native_apply_patch {
        eager_nested_tool_descriptions.push("Native apply_patch is unavailable in this session.".to_string());
    }
    if has_nested_list_files && !read_task_eager_only {
        eager_nested_tool_descriptions.push(
            r#"- `await tools.inspect_files({operation:"list", arguments:{path, include?, exclude?, exclude_directories?, include_hidden?, include_ignored?, include_metadata?, summary_only?, max_depth?, max_entries?}})`: include/exclude/exclude_directories are arrays of case-sensitive basename patterns, never booleans. Default depth 8 and 2000 entries; respects .gitignore inside Git repositories and skips hidden directories unless include_ignored/include_hidden. Returns `{entries:[{path,kind}], truncated, complete}`; check completeness and per-path errors. summary_only:true aggregates counts and bytes. For root-relative patterns and other options, resolve_tool("inspect_files") gives the full contract."#.to_string(),
        );
    }
    // Derive availability from the same admitted group used by resolve_tool,
    // not installation layout, PATH or a sibling inspect_files operation.
    eager_nested_tool_descriptions.push(if has_nested_file_search {
        concat!(
            r#"- `await search_files(pattern, {path?, glob?, fixed?, ignore_case?, lines?, max_per_file?, count_only?, hydrate?, enclosing?, context_lines?, preferred_paths?, page_size?, cursor?, hidden?, no_ignore?})`: uses the admitted `inspect_files/search` operation (trusted bundled ripgrep). "#,
            r#"Returns `{files:[{path,count,lines?,source?,hydration?}],match_count,complete,errors?,hint?}`. "#,
            "By default `files[].lines` is absent. ",
            "Request `lines:true` for `{line,text}` previews (unpaged `max_per_file` defaults to 10); ",
            "hydration, enclosing and pagination imply lines. ",
            "`match_count` counts matching lines, not occurrences. ",
            "With `count_only:true`, read `match_count` and `file_count` instead of `files`; do not request lines, hydration or pagination. ",
            "A string pattern is a regex unless `fixed:true`; an array of 1–64 literals shares one scan. ",
            "Preferred result paths request hydration unless explicitly disabled or counting only. ",
            "Pagination requires at most 128 eligible files before pattern matching. For broad or unknown scopes, omit page_size and cursor for discovery or narrow path/glob first. ",
            r#"For paged results, choose page_size: 1–1000 once; pass the returned continuation as cursor with the same pattern and filters. Counts are page-local; use `pagination.totals` for search totals when available. Check complete and coverage before treating a miss as absence. Line previews can still be truncated; check delivery and recover needed source spans. With enclosing, `files[].enclosures` groups resolved byte spans by hit lines; `context_only_lines` marks verified module-level misses with line context. Native selector errors remain visible."#,
        ).to_owned()
    } else {
        "Native file search is unavailable. Use read_file search selectors for known files.".to_owned()
    });
    if !lazy_builtin_tool_names.is_empty() {
        // Names only: built-ins keep this line stable when external inventories change.
        lazy_builtin_tool_names.sort();
        lazy_builtin_tool_names.dedup();
        eager_nested_tool_descriptions.push(format!(
            "Other built-in nested tools (lazy contracts; resolve_tool(name) and call in the same cell): {}.",
            lazy_builtin_tool_names
                .iter()
                .map(|name| match name.as_str() {
                    "manage_process" => "manage_process (interact with one owned process or wait for a group)",
                    name => name,
                })
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let mut code_mode_tool = create_code_mode_tool(
        has_native_exec_command,
        &direct_only_tool_names,
        &eager_nested_tool_descriptions,
    );
    if matches!(turn_context.session_source, SessionSource::SubAgent(_))
        && let ToolSpec::Freeform(tool) = &mut code_mode_tool
    {
        tool.description.insert_str(0, "Worker capabilities: use native read/search to independently confirm findings. Worker commands and owned process tools follow inherited permissions and validation policy. Commands are not confined to the assignment's write scope, and read-only assignments must stay read-only. External tools remain unavailable. Scoped apply_patch requires a typed writable assignment. Root-owned integration/delegation/acceptance restrictions remain in force. If permitted tools cannot finish the assignment, preserve useful results and report the exact blocked/unverified remainder; a blocked operation is not completion.\n\n");
    }
    phases.mark("exec_description");
    let mut result: Vec<Arc<dyn CoreToolRuntime>> = vec![Arc::new(CodeModeExecuteHandler::new_with_input_schemas(
        code_mode_tool,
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
