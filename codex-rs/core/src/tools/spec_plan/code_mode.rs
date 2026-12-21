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
use super::warm_tool_contract_hashes;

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
    let mut has_nested_apply_patch = false;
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
        if exposure == ToolExposure::DirectModelOnly {
            direct_only_tool_names.push(executor.tool_name().to_string());
            continue;
        }

        if exposure == ToolExposure::Hidden {
            continue;
        }

        let mut spec = executor.spec().clone();
        if let Some(schema) = executor.effective_input_schema() {
            canonical_input_schemas.insert(executor.tool_name().clone(), schema.clone());
        }
        effective_contract_revisions.insert(
            executor.tool_name().clone(),
            executor.effective_contract_revision().to_owned(),
        );
        has_nested_apply_patch |= executor.tool_name() == &ToolName::plain("apply_patch");
        if executor.tool_name() == &ToolName::plain("inspect_files") {
            let routes = executor.runtime().operation_routes();
            has_nested_list_files |= routes.contains_key("list");
            has_nested_file_search |= routes.get("search") == Some(&ToolName::plain("file_search"));
        }
        if executor.authorization_class() != TypedToolClass::DynamicExternal
            && executor.tool_name().name == "read_file"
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
            if executor.authorization_class() != TypedToolClass::DynamicExternal
                && matches!(
                    executor.tool_name().name.as_str(),
                    "exec_command"
                        | "apply_patch"
                        | "read_file"
                        | "read_tool_output"
                        | "update_plan"
                )
                && let Some(mut definition) = codex_tools::code_mode_tool_definition_for_spec(&spec)
            {
                // Detailed result contracts are available through resolve_tool.
                // Eager descriptions retain lifecycle/recovery semantics; do not
                // replay the large transport union on every model generation.
                // Command results get one compact named shape instead: with an
                // `unknown` result, cells reconstruct these fields every turn.
                definition.output_schema =
                    (definition.name == "exec_command")
                        .then(crate::tools::handlers::shell_spec::unified_exec_eager_output_schema);
                // Eager prompt projection only: registration and resolve_tool keep
                // the full contract, and the handlers still decode these fields.
                // Keep legacy and specialized fields off the eager surface; a rejected
                // update_plan names `superseded` and `scope_change_refs` when they apply.
                let withdrawn: &[&str] = match &*definition.name {
                    "read_file" => &[
                        "encoding",
                        "if_file_revision",
                        "resume_filter",
                        "revision",
                    ],
                    "read_tool_output" => &["audit_only", "cell_recovery", "source_thread_id"],
                    "exec_command" => &["login", "tty", "stall_timeout_ms"],
                    "update_plan" => &[
                        "inventory",
                        "measurements",
                        "report_blocked",
                        "scope_change_instructions",
                        "scope_change_refs",
                        "scope_change_reviewed_revision",
                        "superseded",
                    ],
                    _ => &[],
                };
                if let Some(schema) = definition
                    .input_schema
                    .as_mut()
                    .and_then(serde_json::Value::as_object_mut)
                {
                    if definition.name == "update_plan"
                        && let Some(checklist) = schema
                            .get_mut("oneOf")
                            .and_then(serde_json::Value::as_array_mut)
                            .and_then(|branches| {
                                branches.iter_mut().find(|branch| {
                                    branch.pointer("/properties/plan").is_some()
                                })
                            })
                            .and_then(serde_json::Value::as_object_mut)
                    {
                        // Advertise the ordinary checklist branch, not report_blocked.
                        *schema = std::mem::take(checklist);
                        // These constraints involve only deferred inventory and scope changes.
                        schema.remove("allOf");
                    }
                    if let Some(properties) = schema
                        .get_mut("properties")
                        .and_then(serde_json::Value::as_object_mut)
                    {
                        if matches!(&*definition.name, "read_file" | "read_tool_output") {
                            defer_nested_selector_details(properties);
                        }
                        for field in withdrawn {
                            properties.remove(*field);
                        }
                    }
                    // Argument alternatives (such as update_plan's action choices)
                    // declare their own properties. Omit any branch that requires a
                    // withdrawn field, but keep resolve's ordinary revision guard.
                    for combinator in ["oneOf", "anyOf"] {
                        let Some(branches) = schema
                            .get_mut(combinator)
                            .and_then(serde_json::Value::as_array_mut)
                        else {
                            continue;
                        };
                        branches.retain(|branch| {
                            !branch
                                .get("required")
                                .and_then(serde_json::Value::as_array)
                                .is_some_and(|required| {
                                    required.iter().any(|name| {
                                        name.as_str().is_some_and(|name| withdrawn.contains(&name))
                                    })
                                })
                        });
                        for branch in branches.iter_mut() {
                            if let Some(properties) = branch
                                .get_mut("properties")
                                .and_then(serde_json::Value::as_object_mut)
                            {
                                for field in withdrawn {
                                    properties.remove(*field);
                                }
                            }
                        }
                        if branches.is_empty() {
                            schema.remove(combinator);
                        }
                    }
                    if &*definition.name == "read_file" {
                        // `path` is the only advertised locator once its alias is withdrawn.
                        schema.remove("oneOf");
                        schema.insert("required".to_string(), serde_json::json!(["path"]));
                    }
                    if &*definition.name == "read_tool_output" {
                        // Selectors are the only advertised mode once audit_only is withdrawn.
                        schema.remove("oneOf");
                        schema.insert(
                            "required".to_string(),
                            serde_json::json!(["artifact_id", "selectors"]),
                        );
                    }
                }
                // A field's first sentence states its purpose; every request repeats it.
                for schema in [&mut definition.input_schema, &mut definition.output_schema] {
                    if let Some(schema) = schema.as_mut() {
                        keep_first_description_sentences(schema);
                    }
                }
                if definition.name == "apply_patch" {
                    definition.description = codex_prompts::APPLY_PATCH_EAGER_INSTRUCTIONS.trim_end().into();
                } else if definition.name == "exec_command" {
                    definition.description = crate::tools::handlers::shell_spec::eager_exec_command_description(
                        definition.description.contains("Windows safety rules"),
                    )
                    .into();
                } else if definition.name == "read_tool_output" {
                    definition.description =
                        crate::tools::handlers::read_tool_output_spec::EAGER_READ_TOOL_OUTPUT_DESCRIPTION.into();
                } else if definition.name == "read_file" {
                    definition.description =
                        crate::tools::handlers::read_file::eager_read_file_description().into();
                } else if definition.name == "update_plan" {
                    definition.description = "Update a progress checklist or pin task requirements. Choose one action: set for status changes, plan to replace rows, nonempty pin to add requirements, or inventory. At most one step may be in_progress. Combine final status changes and resolve with the current expected_revision. For stored rows needing no change, send only nonempty resolve and exact current expected_revision. Checklist statuses are not proof of task correctness. Use the latest update receipt and retained plan context for revision, step_ids and unresolved obligations. A blocker receipt gives blocked_prerequisite.plan_revision, not the full checklist. For an ordinary inventory:<id> obligation without a bound proof, send inventory separately from checklist actions and resolve, using the current expected_revision and inventory: {dispositions: [{id: \"inventory:<id>\", status: \"verified\", evidence: \"<reference or concrete rationale>\"}]} (no_defect also closes; not_applicable, blocked and unverified leave it open). For registering inventory, native or worker proof, report_blocked, measurements, or scope changes, use resolve_tool(\"update_plan\").description.".into();
                }
                if read_task_eager_only
                    && !matches!(&*definition.name, "read_file" | "read_tool_output")
                {
                    // Advertise the name, not the full eager contract. Keep
                    // registration and authoritative deferred resolution unchanged.
                    lazy_builtin_tool_names.push(definition.name.to_string());
                } else {
                    eager_nested_tool_definitions.push(definition);
                }
            } else if executor.authorization_class() != TypedToolClass::DynamicExternal
                && executor.tool_name().namespace.is_none()
            {
                // Callable, but otherwise named nowhere the model can see.
                lazy_builtin_tool_names.push(executor.tool_name().name.clone());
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
    if !has_nested_apply_patch {
        eager_nested_tool_descriptions.push("Nested apply_patch is unavailable in this session.".to_string());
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
            r#"- `await search_files(pattern, {path?, glob?, fixed?, ignore_case?, lines?, max_per_file?, count_only?, hydrate?, enclosing?, context_lines?, preferred_paths?, page_size?, cursor?, hidden?, no_ignore?})`: uses the admitted `inspect_files/search` operation (trusted bundled ripgrep). Returns `{files:[{path,count,lines?,source?,hydration?}],match_count,complete,errors?,hint?}`. `match_count` counts matching lines, not occurrences. With `count_only:true`, read `match_count` and `file_count` instead of `files`; do not request lines, hydration or pagination. A string pattern is a regex unless `fixed:true`; an array of 1–64 literals shares one scan. Preferred result paths request hydration unless explicitly disabled or counting only. "#,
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
    let has_nested_exec_command = code_mode_nested_tool_specs
        .iter()
        .chain(&deferred_code_mode_nested_tool_specs)
        .any(|spec| matches!(spec, ToolSpec::Function(tool) if tool.name == "exec_command"));
    let mut code_mode_tool = create_code_mode_tool(
        has_nested_exec_command,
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

/// Keep the concrete forms used for ordinary reads and recovery in the eager
/// Code Mode contract. The original spec is registered unchanged for dispatch
/// and its named arguments section remains available on demand.
fn defer_nested_selector_details(properties: &mut serde_json::Map<String, serde_json::Value>) {
    let Some(variants) = properties.get_mut("selectors")
        .and_then(|s| s.get_mut("items"))
        .and_then(|s| s.get_mut("oneOf"))
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    let mut deferred = Vec::new();
    variants.retain(|variant| {
        let Some(kind) = variant.pointer("/properties/kind/enum/0").and_then(serde_json::Value::as_str) else {
            return true;
        };
        if matches!(kind, "structured" | "json_pointer" | "section" | "enclosing" | "tail") {
            deferred.push(kind.to_owned());
            false
        } else {
            true
        }
    });
    if !deferred.is_empty() {
        // A kind-only branch names each available selector without repeating
        // its specialized input schema. It is not an execution validator.
        variants.push(serde_json::json!({
            "type": "object",
            "properties": {"kind": {"type": "string", "enum": deferred}},
            "required": ["kind"],
            "additionalProperties": true,
            "description": "Use resolve_tool(name).section(\"structured\") or .section(\"json_pointer\") for those selectors; other forms are in section(\"arguments\")."
        }));
    }
}

/// Reduces every field description in an eager schema to its first sentence, in place.
fn keep_first_description_sentences(schema: &mut serde_json::Value) {
    match schema {
        serde_json::Value::Object(object) => {
            for (key, value) in object.iter_mut() {
                match value {
                    serde_json::Value::String(text) if key == "description" => {
                        let kept = codex_code_mode::first_sentence(text).len();
                        text.truncate(kept);
                    }
                    _ => keep_first_description_sentences(value),
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                keep_first_description_sentences(item);
            }
        }
        _ => {}
    }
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
