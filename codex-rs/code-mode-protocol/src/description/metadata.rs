use codex_protocol::ToolName;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;

use super::contract_sections::ContractParts;
use super::contract_sections::exceeds_whole_contract;
use super::contract_sections::render_sectioned_contract;
use super::contract_sections::sanitize_contract_text;
use super::schema_ts::SharedFragments;
use super::schema_ts::hoist_shared_fragments;
use super::schema_ts::render_json_schema_to_typescript_recording;

const MCP_RESULT_ENVELOPE: &str = "type CallToolResult<T = unknown> = { content: Array<Record<string, unknown>>; structuredContent?: T; isError?: boolean; _meta?: Record<string, unknown>; };\n";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodeModeToolKind {
    Function,
    Freeform,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolDefinition {
    pub name: String,
    pub tool_name: ToolName,
    /// Immutable rendered contract, shared by per-cell timeout overlays.
    pub description: std::sync::Arc<str>,
    /// Explicit producer-owned shared guidance, never inferred from prose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace_description: Option<std::sync::Arc<str>>,
    pub kind: CodeModeToolKind,
    pub input_schema: Option<JsonValue>,
    pub output_schema: Option<JsonValue>,
    /// Default for this tool only; an explicit per-call timeout takes precedence.
    /// Zero delegates deadline ownership to the tool (host policy only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_timeout_ms: Option<u64>,
}

impl ToolDefinition {
    /// Private post-render annotation carried inside the existing v1 schema
    /// slot. Its value is the exact plain name attested by the registry.
    pub const NATIVE_OWNER_KEY: &'static str = "x-codex-native-owner-v1";
}

pub fn is_code_mode_nested_tool(tool_name: &str) -> bool {
    tool_name != crate::PUBLIC_TOOL_NAME && tool_name != crate::WAIT_TOOL_NAME
}

pub fn normalize_code_mode_identifier(tool_key: &str) -> String {
    let mut identifier = String::new();

    for (index, ch) in tool_key.chars().enumerate() {
        let is_valid = if index == 0 {
            ch == '_' || ch == '$' || ch.is_ascii_alphabetic()
        } else {
            ch == '_' || ch == '$' || ch.is_ascii_alphanumeric()
        };

        if is_valid {
            identifier.push(ch);
        } else {
            identifier.push('_');
        }
    }

    if identifier.is_empty() {
        "_".to_string()
    } else {
        identifier
    }
}

pub fn augment_tool_definition(mut definition: ToolDefinition) -> ToolDefinition {
    if is_code_mode_nested_tool(&definition.name) {
        definition.description = render_code_mode_sample_for_definition(&definition).into();
    }
    definition
}

/// Canonical nested JavaScript identifier. The catalog can also present a
/// shorter, collision-checked spelling without changing this exact name.
pub fn canonical_code_mode_identifier(tool_name: &ToolName) -> String {
    if tool_name.namespace.as_deref() == Some("web") && tool_name.name == "run" {
        return "web.run".to_string();
    }
    use sha2::Digest;
    let raw = tool_name.namespace.as_deref().map_or_else(
        || tool_name.name.clone(), |namespace| format!("{namespace}__{}", tool_name.name),
    );
    let normalized = normalize_code_mode_identifier(&raw);
    if tool_name.namespace.is_none() && normalized == raw { return raw; }
    #[expect(clippy::expect_used, reason = "ToolName serializes only String and Option<String>; retain canonical identity bytes")]
    let identity = serde_json::to_vec(tool_name).expect("tool identity serializes");
    format!("{normalized}__{}", hex::encode(sha2::Sha256::digest(identity)))
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct EnabledToolMetadata {
    pub tool_name: ToolName,
    pub global_name: String,
    #[serde(skip)]
    pub default_timeout_ms: Option<u64>,
    pub description: std::sync::Arc<str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace_description: Option<std::sync::Arc<str>>,
    pub kind: CodeModeToolKind,
}

pub fn render_code_mode_sample(
    description: &str,
    tool_name: &str,
    input_name: &str,
    input_type: String,
    output_type: String,
) -> String {
    let declaration = format!(
        "declare const tools: {{ {} }};",
        render_code_mode_tool_declaration(tool_name, input_name, input_type, output_type, false)
    );
    format!("{description}\n\nexec tool declaration:\n```ts\n{declaration}\n```")
}

struct RenderedToolTypes {
    input_type: String,
    output_type: String,
    input_fragments: SharedFragments,
    output_fragments: SharedFragments,
}

fn render_tool_types(definition: &ToolDefinition) -> RenderedToolTypes {
    let mut input_fragments = SharedFragments::default();
    let input_type = match definition.kind {
        CodeModeToolKind::Function => definition
            .input_schema
            .as_ref()
            .map(|schema| {
                let (rendered, fragments) = render_json_schema_to_typescript_recording(schema);
                input_fragments = fragments;
                rendered
            })
            .unwrap_or_else(|| "unknown".to_string()),
        CodeModeToolKind::Freeform => "string".to_string(),
    };
    let mut output_fragments = SharedFragments::default();
    let output_type = if let Some(structured_content_schema) =
        mcp_structured_content_schema(definition.output_schema.as_ref())
    {
        let (structured_content_type, fragments) =
            render_json_schema_to_typescript_recording(structured_content_schema);
        output_fragments = fragments;
        if structured_content_type == "unknown" {
            "CallToolResult".to_string()
        } else {
            format!("CallToolResult<{structured_content_type}>")
        }
    } else {
        definition
            .output_schema
            .as_ref()
            .map(|schema| {
                let (rendered, fragments) = render_json_schema_to_typescript_recording(schema);
                output_fragments = fragments;
                rendered
            })
            .unwrap_or_else(|| "unknown".to_string())
    };
    RenderedToolTypes {
        input_type,
        output_type,
        input_fragments,
        output_fragments,
    }
}

fn render_code_mode_sample_for_definition(definition: &ToolDefinition) -> String {
    let mut prose = sanitize_contract_text(definition.description.trim());
    let guidance = definition.namespace_description.as_deref().map(str::trim)
        .filter(|text| !text.is_empty()).map(sanitize_contract_text);
    let guidance = guidance.as_deref();
    if let Some(local) = guidance.and_then(|text| prose.strip_prefix(text))
        .and_then(|rest| rest.strip_prefix("\n\n"))
    {
        prose = local.to_owned().into();
    }
    let input_name = match definition.kind {
        CodeModeToolKind::Function => "args",
        CodeModeToolKind::Freeform => "input",
    };
    let RenderedToolTypes {
        mut input_type,
        mut output_type,
        input_fragments,
        output_fragments,
    } = render_tool_types(definition);
    // Lazy resolution already returns this authoritative description. Retain
    // JSON only for projections that lost structure; ordinary tools do not pay
    // for a second schema tree in every cell.
    let mut schemas = Vec::new();
    for (label, schema, incomplete) in [
        (
            "input_schema",
            definition.input_schema.as_ref(),
            input_fragments.incomplete,
        ),
        (
            "output_schema",
            definition.output_schema.as_ref(),
            output_fragments.incomplete,
        ),
    ] {
        if let Some(schema) = schema
            && incomplete
        {
            schemas.push((label, schema.to_string()));
        }
    }
    // One shape reached from several properties, or from both the argument and
    // result schemas, is described once and referenced by name afterwards.
    let aliases = hoist_shared_fragments(
        &[&input_fragments, &output_fragments],
        &mut [&mut input_type, &mut output_type],
    );
    let mut preamble = String::new();
    if mcp_structured_content_schema(definition.output_schema.as_ref()).is_some() {
        preamble.push_str(MCP_RESULT_ENVELOPE);
    }
    for alias in &aliases {
        preamble.push_str(alias);
        preamble.push('\n');
    }
    let result_name = if definition.name == "tool_search" {
        use std::fmt::Write as _;
        let _ = writeln!(preamble, "type CodeModeToolSearchResult = {output_type};");
        "CodeModeToolSearchResult"
    } else {
        &output_type
    };
    let declaration = render_code_mode_tool_declaration(
        &definition.name, input_name, input_type.clone(), result_name.to_owned(), false
    );
    let core_bytes = guidance.map_or(0, |text| text.len() + 2)
        .saturating_add(prose.len())
        .saturating_add(preamble.len())
        .saturating_add(declaration.len())
        .saturating_add(64)
        .saturating_add(schemas.iter().map(|(label, schema)| label.len() + schema.len() + 80).sum::<usize>());
    // These groups advertise focused operation/lifecycle sections even when
    // a session's trimmed schema would otherwise fit in the whole contract.
    let focused_group = definition.tool_name.namespace.is_none()
        && matches!(definition.tool_name.name.as_str(), "inspect_files" | "manage_process");
    if !focused_group && !exceeds_whole_contract(core_bytes) {
        use std::fmt::Write as _;
        let mut whole = String::with_capacity(core_bytes);
        if let Some(guidance) = guidance {
            let _ = write!(whole, "{guidance}\n\n");
        }
        whole.push_str(&prose);
        for (label, schema) in schemas {
            let _ = write!(whole, "\n\nAuthoritative {label} (TypeScript projection incomplete):\n```json\n{schema}\n```");
        }
        let _ = write!(whole, "\n\nexec tool declaration:\n```ts\n{preamble}declare const tools: {{ {declaration} }};\n```");
        return sanitize_contract_text(&whole).into_owned();
    }
    drop(preamble);
    drop(declaration);
    // The freeform producer appends a grammar with blank lines between rules.
    // Keep existing per-rule sections, but also expose the whole definition in
    // order; prose splitting otherwise separates rules and even the imports.
    if definition.kind == CodeModeToolKind::Freeform
        && let Some((_, format)) = prose.rsplit_once("\n\nFreeform format: ")
        && let Some((_, grammar)) = format.split_once('\n')
        && !grammar.trim().is_empty()
    {
        schemas.push(("grammar", grammar.to_owned()));
    }
    // Reuse the owner's byte-range paragraph without making callers fetch
    // unrelated snapshot, structural selection and HTML contracts.
    if definition.tool_name.namespace.is_none()
        && definition.tool_name.name == "read_file"
        && let Some(raw_bytes) = prose.split("\n\n")
            .find(|paragraph| paragraph.starts_with("For raw binary inspection "))
    {
        schemas.push(("raw_byte_ranges", raw_bytes.to_owned()));
        // Keep the reference at the end of the overview paragraph so it
        // stays in details instead of fitting separately into the compact core.
        prose = prose.replacen(
            &format!("\n\n{raw_bytes}"),
            " For original-byte reads, see `section(\"raw_byte_ranges\")`.",
            1,
        ).into();
    }
    let (mut needs_input_root, mut needs_output_root) = (false, false);
    if definition.tool_name.namespace.is_none() {
        add_focused_contracts(definition, &mut schemas, &mut needs_input_root, &mut needs_output_root);
    }
    // Process workflows often need one lifecycle control, not both complete
    // command signatures. Quote the registered field, including its restrictions;
    // the ordinary arguments section remains the full cross-field contract.
    if definition.tool_name.namespace.is_none() {
        let fields: &[(&str, &str)] = match definition.tool_name.name.as_str() {
            "exec_command" => &[("piped_input", "pipe_stdin")],
            "manage_process" => &[
                ("pipe_eof", "close_stdin"),
                ("stdin_acknowledgement", "acknowledge_only"),
                ("shutdown", "terminate"),
                ("status_only", "status_only"),
                ("event_filter", "event_filter"),
            ],
            _ => &[],
        };
        let input = definition.input_schema.as_ref();
        let arguments = if definition.tool_name.name == "manage_process" {
            input.and_then(|schema| group_operation(schema, "interact"))
                .and_then(|branch| branch.pointer("/properties/arguments"))
        } else {
            input
        };
        for &(section, field) in fields {
            if let Some(property) = arguments.and_then(|schema| schema.get("properties"))
                .and_then(|properties| properties.get(field))
            {
                let prefix = if definition.tool_name.name == "manage_process" {
                    "In the `arguments` of `manage_process` operation `interact`: "
                } else {
                    ""
                };
                let suffix = focused_root_notice(property, "input_schema", &mut needs_input_root);
                schemas.push((section, format!("{prefix}{field}: {property}{suffix}")));
            }
        }
    }
    if definition.tool_name.namespace.is_none() && definition.tool_name.name == "manage_process"
        && let Some(schema) = definition.output_schema.as_ref()
    {
        // Identify observation results by discriminator, not by the grouped
        // output union or the interact owner's nested result order.
        for (section, discriminator) in [
            ("status_result", "/properties/status_only/const"),
            ("event_result", "/properties/subscription_closed/const"),
        ] {
            if let Some(branch) = unique_output_variant(schema, |branch| {
                branch.pointer(discriminator).and_then(JsonValue::as_bool) == Some(true)
                    && (section != "status_result" || branch.pointer("/properties/status").is_some())
            }) {
                let suffix = focused_root_notice(branch, "output_schema", &mut needs_output_root);
                schemas.push((section, format!("{branch}{suffix}")));
            }
        }
    }
    for (label, needed, root) in [
        ("input_schema", needs_input_root, definition.input_schema.as_ref()),
        ("output_schema", needs_output_root, definition.output_schema.as_ref()),
    ] {
        if needed && !schemas.iter().any(|(existing, _)| *existing == label)
            && let Some(root) = root
        {
            schemas.push((label, root.to_string()));
        }
    }
    render_sectioned_contract(ContractParts {
        tool_name: &definition.name,
        input_name,
        guidance,
        prose: &prose,
        result_envelope: mcp_structured_content_schema(definition.output_schema.as_ref())
            .is_some()
            .then_some(MCP_RESULT_ENVELOPE),
        aliases: &aliases,
        input_type: &input_type,
        output_type: &output_type,
        schemas,
    })
}

fn focused_root_notice(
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

fn group_operation<'a>(schema: &'a JsonValue, operation: &str) -> Option<&'a JsonValue> {
    let mut matches = schema.get("oneOf")?.as_array()?.iter().filter(|branch| {
        branch.pointer("/properties/operation/enum/0").and_then(JsonValue::as_str)
            == Some(operation)
    });
    matches.next().filter(|_| matches.next().is_none())
}

fn unique_output_variant(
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

fn add_focused_contracts<'a>(
    definition: &'a ToolDefinition,
    sections: &mut Vec<(&'a str, String)>,
    needs_input_root: &mut bool,
    needs_output_root: &mut bool,
) {
    // Native groups can be trimmed per session. Use their declared discriminators,
    // not an independent list of operations or the order of the union branches.
    if matches!(
        definition.tool_name.name.as_str(),
        "inspect_files" | "inspect_git" | "inspect_environment" | "inspect_artifacts"
            | "manage_process" | "mcp_resources"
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
                sections.push((operation, format!("{branch}{suffix}")));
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
                    "Content selection, not audit_only. Check continuation_stop.resumable and remaining_selectors on incomplete delivery. Each results[] row echoes selector; canonical_range uses half-open source bytes. For search-specific value fields see result.\nReceipt fields: {receipt}\nNon-search results[] fields: {row}{suffix}"
                )));
            }
        }
        "update_plan" => {
            let Some(actions) = definition.input_schema.as_ref()
                .and_then(|schema| schema.get("oneOf"))
                .and_then(JsonValue::as_array)
            else {
                return;
            };
            for action in actions {
                let Some(properties) = action.get("properties") else { continue };
                if properties.get("report_blocked").is_some() {
                    let suffix = focused_root_notice(action, "input_schema", needs_input_root);
                    sections.push(("report_blocked", format!("{action}{suffix}")));
                    continue;
                }
                for (label, keys) in [
                    ("inventory", &["inventory", "expected_revision"][..]),
                    ("measurements", &["measurements"][..]),
                    ("scope_change", &[
                        "superseded", "scope_change_refs", "scope_change_instructions",
                        "scope_change_reviewed_revision", "expected_revision",
                    ][..]),
                ] {
                    if let Some(fields) = selected_properties(properties, keys) {
                        let suffix = focused_root_notice(&fields, "input_schema", needs_input_root);
                        sections.push((label, format!(
                            "Checklist field schemas, not standalone arguments. Follow the action and revision rules in the core and arguments sections.\n{fields}{suffix}"
                        )));
                    }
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

/// Render one model-visible contract bundle. Shared shapes are named once across
/// tools as well as within each tool, and all aliases use the same name scope.
/// Individual lazy descriptions remain self-contained through augment_tool_definition.
pub fn render_code_mode_tool_bundle(definitions: &[ToolDefinition]) -> String {
    let mut types = Vec::with_capacity(definitions.len());
    let mut fragments = Vec::with_capacity(definitions.len() * 2);
    for definition in definitions {
        let rendered = render_tool_types(definition);
        types.push((rendered.input_type, rendered.output_type));
        fragments.extend([rendered.input_fragments, rendered.output_fragments]);
    }
    let fragment_refs = fragments.iter().collect::<Vec<_>>();
    let mut type_refs = types
        .iter_mut()
        .flat_map(|(input, output)| [input, output])
        .collect::<Vec<_>>();
    let aliases = hoist_shared_fragments(&fragment_refs, &mut type_refs);
    let mut output = String::new();
    let mut shared = std::collections::BTreeSet::new();
    for definition in definitions {
        let guidance = definition.namespace_description.as_deref().map(str::trim).filter(|text| !text.is_empty());
        if let Some(guidance) = guidance
            && shared.insert((definition.tool_name.namespace.as_deref(), guidance))
        {
            output.push_str(&format!("### Namespace {} instructions\n{guidance}\n\n", definition.tool_name.namespace.as_deref().unwrap_or("shared")));
        }
        let local = guidance.and_then(|guidance| definition.description.strip_prefix(guidance))
            .and_then(|rest| rest.strip_prefix("\n\n")).unwrap_or(&definition.description);
        if !local.trim().is_empty() {
            output.push_str(&format!(
                "### {}\n{}\n\n",
                definition.name,
                local.trim()
            ));
        }
    }
    output.push_str("exec tool declarations:\n```ts\n");
    if definitions.iter().any(|definition| {
        mcp_structured_content_schema(definition.output_schema.as_ref()).is_some()
    }) {
        output.push_str(MCP_RESULT_ENVELOPE);
    }
    for alias in aliases {
        output.push_str(&alias);
        output.push('\n');
    }
    let mut declarations = Vec::with_capacity(definitions.len());
    for (index, (definition, (input_type, mut output_type))) in
        definitions.iter().zip(types).enumerate()
    {
        if fragments[index * 2].incomplete || fragments[index * 2 + 1].incomplete {
            output.push_str(&format!(
                "// Use resolve_tool({}) for its authoritative JSON schema; do not infer arguments from unknown.\n",
                JsonValue::String(definition.name.clone())
            ));
        }
        if definition.name == "tool_search" {
            output.push_str(&format!("type CodeModeToolSearchResult = {output_type};\n"));
            output_type = "CodeModeToolSearchResult".to_string();
        }
        let input_name = match definition.kind {
            CodeModeToolKind::Function => "args",
            CodeModeToolKind::Freeform => "input",
        };
        declarations.push(render_code_mode_tool_declaration(
            &definition.name,
            input_name,
            input_type,
            output_type,
            definitions.len() > 1,
        ));
    }
    if declarations.len() > 1 {
        output.push_str("type ToolCallOptions = { timeout_ms?: number };\n");
    }
    output.push_str("declare const tools: {\n");
    for declaration in declarations {
        output.push_str(&declaration);
        output.push('\n');
    }
    output.push_str("};\n```");
    output
}

pub(super) fn render_code_mode_tool_declaration(
    tool_name: &str,
    input_name: &str,
    input_type: String,
    output_type: String,
    shared_options: bool,
) -> String {
    let qualified = tool_name.split_once('.').filter(|(namespace, member)| {
        !namespace.is_empty()
            && !member.is_empty()
            && normalize_code_mode_identifier(namespace) == *namespace
            && normalize_code_mode_identifier(member) == *member
    });
    let tool_name = qualified
        .map_or_else(|| normalize_code_mode_identifier(tool_name), |(_, member)| member.to_string());
    let options_type = if shared_options {
        "ToolCallOptions"
    } else {
        "{ timeout_ms?: number }"
    };
    let method = format!(
        "{tool_name}({input_name}: {input_type}, options?: {options_type}): Promise<{output_type}>;"
    );
    match qualified {
        Some((namespace, _)) => format!("{namespace}: {{ {method} }};"),
        None => method,
    }
}

pub(super) fn mcp_structured_content_schema(output_schema: Option<&JsonValue>) -> Option<&JsonValue> {
    let output_schema = output_schema?;
    // Registration, rather than coincidental property names, establishes this
    // envelope and the independent reference root of its embedded payload schema.
    // Ordinary output schemas use the general renderer with their enclosing root.
    if output_schema.get(crate::MCP_RESULT_SCHEMA_MARKER) != Some(&JsonValue::Bool(true)) {
        return None;
    }
    output_schema.get("properties")?.get("structuredContent")
}
