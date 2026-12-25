//! Owns the shortened contract of a built-in tool shown eagerly in Code Mode.

#[derive(Clone, Copy)]
pub(super) enum EagerBuiltin {
    ExecCommand,
    ApplyPatch,
    ReadFile,
    ReadToolOutput,
    UpdatePlan,
}

/// Keep the concrete forms used for ordinary reads and recovery in the eager
/// Code Mode contract. The original spec is registered unchanged for dispatch
/// and its named arguments section remains available on demand.
pub(super) fn defer_nested_selector_details(properties: &mut serde_json::Map<String, serde_json::Value>) {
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
pub(super) fn keep_first_description_sentences(schema: &mut serde_json::Value) {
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

pub(super) fn shorten_eager_contract(
    kind: EagerBuiltin,
    definition: &mut codex_code_mode::ToolDefinition,
) -> bool {
    definition.output_schema = matches!(kind, EagerBuiltin::ExecCommand)
        .then(crate::tools::handlers::shell_spec::unified_exec_eager_output_schema);
    // Eager prompt projection only: registration and resolve_tool keep
    // the full contract, and the handlers still decode these fields.
    // Keep legacy and specialized fields off the eager surface; a rejected
    // update_plan names `superseded` and `scope_change_refs` when they apply.
    let is_read = matches!(kind, EagerBuiltin::ReadFile | EagerBuiltin::ReadToolOutput);
    let withdrawn: &[&str] = match kind {
        EagerBuiltin::ReadFile => &[
            "encoding",
            "if_file_revision",
            "resume_filter",
            "revision",
        ],
        EagerBuiltin::ReadToolOutput => &["audit_only", "cell_recovery", "source_thread_id"],
        EagerBuiltin::ExecCommand => &["login", "tty", "stall_timeout_ms"],
        EagerBuiltin::UpdatePlan => &[
            "inventory",
            "measurements",
            "report_blocked",
            "scope_change_instructions",
            "scope_change_refs",
            "scope_change_reviewed_revision",
            "superseded",
        ],
        EagerBuiltin::ApplyPatch => &[],
    };
    if let Some(schema) = definition
        .input_schema
        .as_mut()
        .and_then(serde_json::Value::as_object_mut)
    {
        if matches!(kind, EagerBuiltin::UpdatePlan)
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
            if is_read {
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
        // Only the ordinary path or selector mode remains after withdrawal.
        let required = match kind {
            EagerBuiltin::ReadFile => Some(serde_json::json!(["path"])),
            EagerBuiltin::ReadToolOutput => Some(serde_json::json!(["artifact_id", "selectors"])),
            EagerBuiltin::ApplyPatch | EagerBuiltin::ExecCommand | EagerBuiltin::UpdatePlan => None,
        };
        if let Some(required) = required {
            schema.remove("oneOf");
            schema.insert("required".to_string(), required);
        }
    }
    // A field's first sentence states its purpose; every request repeats it.
    for schema in [&mut definition.input_schema, &mut definition.output_schema] {
        if let Some(schema) = schema.as_mut() {
            keep_first_description_sentences(schema);
        }
    }
    definition.description = match kind {
        EagerBuiltin::ApplyPatch => codex_prompts::APPLY_PATCH_EAGER_INSTRUCTIONS.trim_end().into(),
        EagerBuiltin::ExecCommand => crate::tools::handlers::shell_spec::eager_exec_command_description(
            definition.description.contains("Windows safety rules"),
        )
        .into(),
        EagerBuiltin::ReadToolOutput => {
            crate::tools::handlers::read_tool_output_spec::EAGER_READ_TOOL_OUTPUT_DESCRIPTION.into()
        }
        EagerBuiltin::ReadFile => crate::tools::handlers::read_file::eager_read_file_description().into(),
        EagerBuiltin::UpdatePlan => "Update a progress checklist or pin task requirements. \
                        Choose one action: set for status changes, plan to replace rows, nonempty pin to add requirements, or inventory. \
                        At most one step may be in_progress. \
                        Combine final status changes and resolve with the current expected_revision. \
                        For resolve-only use set_plan_status(prior, [], verifiedIds) or send only nonempty resolve and the exact current expected_revision. \
                        Checklist statuses are not proof of task correctness. \
                        Use the latest update receipt and retained plan context for revision, step_ids and unresolved obligations. \
                        A blocker receipt gives blocked_prerequisite.plan_revision, not the full checklist. \
                        For an ordinary inventory:<id> obligation without a bound proof, send inventory separately from checklist actions and resolve, using the current expected_revision and inventory: {dispositions: [{id: \"inventory:<id>\", status: \"verified\", evidence: \"<reference or concrete rationale>\"}]} (no_defect also closes; not_applicable, blocked and unverified leave it open). \
                        For closing steps with set_plan_status and self_review, registering inventory, native or worker proof, report_blocked, measurements, or scope changes, use resolve_tool(\"update_plan\").description and the sections it lists.".into(),
    };
    is_read
}
