//! Owns the per-operation contract sections of large tools.

use serde_json::Value as JsonValue;

use crate::description::contract_sections::exceeds_section;
use crate::description::exec_prompt::RECOVER_OUTPUT;
use crate::description::schema_ts::hoist_shared_fragments;
use crate::description::schema_ts::render_json_schema_to_typescript_recording;
use crate::description::tool_definition::ToolDefinition;

const OPERATION_RETURNS: &str = "\nReturns (fields marked ? can be absent):\n";
const OPERATION_RETURNS_LATER: &str = "\nThe result type is in the next numbered section of this operation.";
const OPERATION_RESULT_SCHEMA: &str = "\nReturns a value of this JSON schema:\n";

const SELECTION_RECEIPT_GUIDANCE: &str =
    "Content selection, not audit_only. Check continuation_stop.resumable and remaining_selectors on incomplete delivery. Each results[] row echoes selector; canonical_range uses half-open source bytes. For search-specific value fields see result.";
const CHECKLIST_FIELDS_GUIDANCE: &str =
    "Checklist field schemas, not standalone arguments. Follow the action and revision rules in the core and arguments sections.";

pub(super) fn focused_root_notice(
    fragment: &JsonValue,
    label: &str,
    needs_root: &mut bool,
) -> String {
    // A projection can cross a resource boundary even with a relative ref.
    // Preserve the original root rather than inlining/transplanting targets.
    fn needs_reference_root(value: &JsonValue) -> bool {
        match value {
            // A property named id is not itself a resource identifier.
            JsonValue::Object(fields) => fields.iter().any(|(key, value)| {
                value.is_string()
                    && matches!(key.as_str(), "$ref" | "$dynamicRef" | "$recursiveRef" | "$anchor" | "$id" | "id")
            }) || fields.values().any(needs_reference_root),
            JsonValue::Array(values) => values.iter().any(needs_reference_root),
            _ => false,
        }
    }
    if !needs_reference_root(fragment) {
        return String::new();
    }
    *needs_root = true;
    format!("\nReference context: resolve references using the original schema in section(\"{label}\") (and numbered continuation sections) at their original locations, not this excerpt.")
}

pub(super) fn group_operation<'a>(schema: &'a JsonValue, operation: &str) -> Option<&'a JsonValue> {
    let mut matches = schema.get("oneOf")?.as_array()?.iter().filter(|branch| {
        branch.pointer("/properties/operation/enum/0").and_then(JsonValue::as_str)
            == Some(operation)
    });
    matches.next().filter(|_| matches.next().is_none())
}

pub(super) fn unique_output_variant(
    schema: &JsonValue,
    matches: impl Fn(&JsonValue) -> bool,
) -> Option<&JsonValue> {
    let mut remaining = vec![schema];
    let mut selected = None;
    while let Some(branch) = remaining.pop() {
        if matches(branch) {
            if selected.replace(branch).is_some() {
                return None;
            }
        } else if let Some(children) = branch.get("anyOf").and_then(JsonValue::as_array) {
            remaining.extend(children);
        }
    }
    selected
}

/// What one operation returns, as a declaration that needs no other section. A script that
/// reads only its operation's section otherwise has to guess the fields of the result.
fn operation_result(results: Option<&JsonValue>, operation: &str) -> String {
    let Some(schema) = results.and_then(|results| results.get(operation)) else {
        return String::new();
    };
    let (mut result, fragments) = render_json_schema_to_typescript_recording(schema);
    // The projection marks in place what it leaves out, such as a bound. Only a
    // projection without any shape needs the schema itself.
    if fragments.incomplete && result.starts_with("unknown") {
        return format!("{OPERATION_RESULT_SCHEMA}{schema}");
    }
    let aliases = hoist_shared_fragments(&[&fragments], &mut [&mut result]);
    let mut text = OPERATION_RETURNS.to_owned();
    for alias in aliases {
        text.push_str(&alias);
        text.push('\n');
    }
    text.push_str(&result);
    text
}

pub(super) fn add_focused_contracts<'a>(
    definition: &'a ToolDefinition,
    operation_results: Option<&JsonValue>,
    sections: &mut Vec<(&'a str, String)>,
    needs_input_root: &mut bool,
    needs_output_root: &mut bool,
) {
    // Native groups can be trimmed per session. Use their declared discriminators,
    // not an independent list of operations or the order of the union branches.
    if matches!(
        definition.tool_name.name.as_str(),
        "inspect_architecture" | "inspect_code" | "inspect_files" | "inspect_git" | "manage_process" | "mcp_resources"
    ) && let Some(schema) = &definition.input_schema
        && let Some(operations) = schema
            .pointer("/properties/operation/enum")
            .and_then(JsonValue::as_array)
        && operations.len() <= 64
    {
        let mut seen = std::collections::BTreeSet::new();
        for operation in operations.iter().filter_map(JsonValue::as_str) {
            // Section labels are part of the wire format, not free-form schema text.
            if !operation.is_empty() && operation.len() <= 64
                && operation.bytes().all(|byte| byte.is_ascii_lowercase() || byte == b'_')
                && seen.insert(operation)
                && let Some(branch) = group_operation(schema, operation)
            {
                let suffix = focused_root_notice(branch, "input_schema", needs_input_root);
                let returns = operation_result(operation_results, operation);
                let arguments = format!("{branch}{suffix}");
                // Both share one section when it stays printable. Otherwise the
                // result becomes the next numbered part instead of a cut in the middle.
                if !returns.is_empty() && exceeds_section(arguments.len() + returns.len()) {
                    sections.push((operation, format!("{arguments}{OPERATION_RETURNS_LATER}")));
                    sections.push((operation, returns));
                } else {
                    sections.push((operation, format!("{arguments}{returns}")));
                }
            }
        }
    }
    match definition.tool_name.name.as_str() {
        "read_file" | "read_tool_output" => {
            // Reuse only the requested selector branch, rather than the whole union.
            if let Some(variants) = definition.input_schema.as_ref()
                .and_then(|schema| schema.pointer("/properties/selectors/items/oneOf"))
                .and_then(JsonValue::as_array)
            {
                for kind in ["structured", "json_pointer"] {
                    if let Some(branch) = variants.iter().find(|branch| {
                        branch.pointer("/properties/kind/enum/0").and_then(JsonValue::as_str)
                            == Some(kind)
                    }) {
                        let suffix = focused_root_notice(branch, "input_schema", needs_input_root);
                        sections.push((kind, format!("{branch}{suffix}")));
                    }
                }
            }
            if definition.tool_name.name == "read_tool_output"
                && let Some(schema) = &definition.output_schema
                && let Some(receipt) = selection_receipt_properties(schema)
                && let Some(row) = exact_selection_row_properties(schema)
            {
                let mut referenced = false;
                let receipt_hint = focused_root_notice(&receipt, "output_schema", &mut referenced);
                let row_hint = focused_root_notice(&row, "output_schema", &mut referenced);
                *needs_output_root |= referenced;
                let suffix = if receipt_hint.is_empty() { row_hint } else { receipt_hint };
                sections.push(("selection_receipt", format!(
                    "{SELECTION_RECEIPT_GUIDANCE}\n{RECOVER_OUTPUT}\nReceipt fields: {receipt}\nNon-search results[] fields: {row}{suffix}"
                )));
            }
        }
        "update_plan" => {
            let Some(properties) = definition.input_schema.as_ref()
                .and_then(|schema| schema.get("properties"))
            else {
                return;
            };
            for (label, keys) in [
                ("breakdown", &["add", "expected_revision"][..]),
                ("inventory", &["inventory", "expected_revision"][..]),
                ("withdrawal", &["withdrawn", "expected_revision"][..]),
            ] {
                if let Some(fields) = selected_properties(properties, keys) {
                    let suffix = focused_root_notice(&fields, "input_schema", needs_input_root);
                    sections.push((label, format!(
                        "{CHECKLIST_FIELDS_GUIDANCE}\n{fields}{suffix}"
                    )));
                }
            }
        }
        "exec_command" | "manage_process" => {
            let Some(schema) = definition.output_schema.as_ref() else {
                return;
            };
            let ordinary = if definition.tool_name.name == "manage_process" {
                // Observation-only and group wait results are not stream drains.
                let Some(branch) = unique_output_variant(schema, |branch| {
                    branch.pointer("/properties/streams_complete").is_some()
                }) else {
                    return;
                };
                branch
            } else {
                schema
            };
            let Some(properties) = ordinary.get("properties") else {
                return;
            };
            if definition.tool_name.name == "exec_command"
                && let Some(fields) = selected_properties(properties, &[
                    "execution_state", "exit_code", "session_id", "process_exited", "output_drained",
                    "success", "search_no_match", "outcome", "shutdown", "completion_recovered", "completion_provenance",
                    "continuation", "pending_deferred_completions",
                    "produced_stdout_bytes", "delivered_view_bytes", "output_reference",
                    "raw_output_artifact_id", "recovery",
                ])
            {
                let suffix = focused_root_notice(&fields, "output_schema", needs_output_root);
                sections.push(("output_custody", format!("{fields}{suffix}")));
            }
            if let Some(mut fields) = selected_properties(properties, &[
                "streams_complete", "stream_chunks_complete", "stream_ranges", "stdout", "stderr",
            ]) {
                if let Some(mixed) = properties.get("mixed_search") {
                    fields["mixed_search"] = mixed.clone();
                }
                let suffix = focused_root_notice(&fields, "output_schema", needs_output_root);
                sections.push(("separate_streams", format!("{fields}{suffix}")));
            }
        }
        _ => {}
    }
}

fn selection_receipt_properties(schema: &JsonValue) -> Option<JsonValue> {
    // Identify the content branch by its delivery fields, not its position
    // beside the audit.
    let mut content = schema.get("anyOf")?.as_array()?.iter().filter_map(|branch| {
        selected_properties(branch.get("properties")?, &[
            "artifact_id", "canonical_sha256", "historical_authenticity",
            "retained_artifact_complete", "delivered_selection_complete",
        ])
    });
    let receipt = content.next()?;
    content.next().is_none().then_some(receipt)
}

fn exact_selection_row_properties(schema: &JsonValue) -> Option<JsonValue> {
    let mut exact = schema.pointer("/$defs/result/oneOf")?.as_array()?.iter().filter_map(|row| {
        let kinds = row.pointer("/properties/selector/oneOf")?.as_array()?;
        if !kinds.iter().any(|selector| {
            selector.pointer("/properties/kind/enum/0").and_then(JsonValue::as_str) == Some("lines")
        }) {
            return None;
        }
        selected_properties(row.get("properties")?, &[
            "status", "complete", "text", "data_base64", "value", "exact_bytes",
        ])
    });
    let row = exact.next()?;
    exact.next().is_none().then_some(row)
}

fn selected_properties(properties: &JsonValue, names: &[&str]) -> Option<JsonValue> {
    names.iter().map(|&name| Some((name.to_owned(), properties.get(name)?.clone())))
        .collect::<Option<serde_json::Map<_, _>>>()
        .map(JsonValue::Object)
}
