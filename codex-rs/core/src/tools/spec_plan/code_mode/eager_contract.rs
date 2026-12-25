//! Owns the shortened contract of a built-in tool shown eagerly in Code Mode.

const DEFERRED_SELECTOR_FORMS: &str =
    "Use resolve_tool(name).section(\"structured\") or .section(\"json_pointer\") for those selectors; other forms are in section(\"arguments\").";

#[derive(Clone, Copy)]
pub(super) enum EagerBuiltin {
    ExecCommand,
    ApplyPatch,
    ReadFile,
    ReadToolOutput,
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
            "description": DEFERRED_SELECTOR_FORMS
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
    // Keep legacy and specialized fields off the eager surface.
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
        EagerBuiltin::ApplyPatch => &[],
    };
    if let Some(schema) = definition
        .input_schema
        .as_mut()
        .and_then(serde_json::Value::as_object_mut)
    {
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
        // Only the ordinary path or selector mode remains after withdrawal.
        let required = match kind {
            EagerBuiltin::ReadFile => Some(serde_json::json!(["path"])),
            EagerBuiltin::ReadToolOutput => Some(serde_json::json!(["artifact_id", "selectors"])),
            EagerBuiltin::ApplyPatch | EagerBuiltin::ExecCommand => None,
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
        EagerBuiltin::ApplyPatch => codex_prompts::APPLY_PATCH_EAGER_INSTRUCTIONS.into(),
        EagerBuiltin::ExecCommand => crate::tools::handlers::shell_spec::eager_exec_command_description(
            crate::tools::handlers::shell_spec::has_windows_shell_guidance(&definition.description),
        )
        .into(),
        EagerBuiltin::ReadToolOutput => {
            crate::tools::handlers::read_tool_output_spec::EAGER_READ_TOOL_OUTPUT_DESCRIPTION.into()
        }
        EagerBuiltin::ReadFile => crate::tools::handlers::read_file::eager_read_file_description().into(),
    };
    is_read
}
