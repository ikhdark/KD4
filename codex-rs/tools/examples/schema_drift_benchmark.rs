//! Bounded component observations for KDR's discovery --workload schema-drift.
//! Exercises production parsing, effective-contract normalization and declaration
//! rendering. Timings are component costs, not end-to-end performance claims.
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde_json::Value;
use serde_json::json;
use std::collections::HashMap;
use std::hint::black_box;
use std::time::Instant;

fn tool(schema: &Value) -> ToolSpec {
    let raw: rmcp::model::Tool = serde_json::from_value(json!({
        "name": "lookup", "description": "Read a record.", "inputSchema": schema,
    }))
    .expect("bounded MCP metadata");
    ToolSpec::Function(codex_tools::tool_definition_to_responses_api_tool(
        codex_tools::parse_mcp_tool(&raw).expect("MCP contract"),
    ))
}

fn baseline(schema: &Value) -> ToolSpec {
    let mut spec = tool(schema);
    // Source-bound control for the previous original-schema disclosure owner:
    // MCP copied producer serialization directly into this description.
    if let ToolSpec::Function(tool) = &mut spec {
        tool.description = format!(
            "Read a record.\nThe parameter schema is a permissive projection. The following original JSON Schema is authoritative and is validated before dispatch:\n{schema}",
        );
    }
    spec
}

fn effective(spec: &ToolSpec, schema: &Value) -> String {
    spec.effective_callable_contract(&ToolName::plain("lookup"), Some(schema))
        .expect("exact callable")
        .to_string()
}

// Value equality can ignore object-key order; the provider's serialized tool
// surface cannot. Compare the Responses consumer's tree without re-encoding it.
fn same_wire(left: &[Value], right: &[Value]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| same_wire_value(a, b))
}

fn same_wire_value(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Array(left), Value::Array(right)) => same_wire(left, right),
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left.iter().zip(right).all(|((a_key, a), (b_key, b))| {
                    a_key == b_key && same_wire_value(a, b)
                })
        }
        _ => left == right,
    }
}

// Observe wire and revision behavior independently of the original timed arms.
fn observe_dependency_order(schema: &Value) -> Value {
    let tool_representation = |schema: &Value| {
        let spec = tool(schema);
        let revision = effective(&spec, schema);
        let artifact = codex_tools::ToolSchemaArtifact::new(vec![spec]);
        (
            artifact.responses_api_tools().expect("Responses tool JSON"),
            revision,
            artifact.digest(),
        )
    };
    let observe = |keyword: &str| {
        let representation = |names: &[&str]| {
            let mut input = schema.clone();
            input
                .as_object_mut()
                .expect("object")
                .remove("dependentRequired");
            input["$schema"] = json!(if keyword == "dependencies" {
                "http://json-schema.org/draft-07/schema#"
            } else {
                "https://json-schema.org/draft/2020-12/schema"
            });
            // Don't make the dependency on tag redundant with a global requirement.
            input["required"] = json!(["value"]);
            input[keyword] = json!({"value": names});
            tool_representation(&input)
        };
        let (first_wire, first_revision, first_digest) = representation(&["tag", "other"]);
        let (second_wire, second_revision, second_digest) = representation(&["other", "tag"]);
        let (changed_wire, changed_revision, changed_digest) = representation(&["other"]);
        let (first_duplicate_wire, first_duplicate_revision, first_duplicate_digest) =
            representation(&["tag", "other", "tag"]);
        let (second_duplicate_wire, second_duplicate_revision, second_duplicate_digest) =
            representation(&["other", "tag", "tag"]);
        json!({
            "keyword": keyword,
            "wire_stable_under_permutation": same_wire(&first_wire, &second_wire),
            "revision_stable_under_permutation": first_revision == second_revision,
            "artifact_stable_under_permutation": first_digest == second_digest,
            "wire_changes_for_removed_requirement": !same_wire(&first_wire, &changed_wire),
            "revision_changes_for_removed_requirement": first_revision != changed_revision,
            "artifact_changes_for_removed_requirement": first_digest != changed_digest,
            "duplicate_lists_left_as_authored": !same_wire(&first_duplicate_wire, &second_duplicate_wire)
                || first_duplicate_revision != second_duplicate_revision
                || first_duplicate_digest != second_duplicate_digest,
        })
    };
    json!([observe("dependentRequired"), observe("dependencies")])
}

// Compare the Responses wire surface and lazy Code Mode outputs, not just the revision hash.
fn observe_schema_presentation(schema: &Value, object_reordered: &Value, reordered: &Value) -> Value {
    let raw_source_distinct = schema.to_string() != object_reordered.to_string();
    assert!(
        raw_source_distinct,
        "object-order fixture must differ before normalization",
    );
    let representation = |input: &Value| {
        let spec = tool(input);
        let definitions = codex_tools::collect_code_mode_tool_definitions_with_input_schemas(
            [&spec],
            &HashMap::from([(ToolName::plain("lookup"), input.clone())]),
        );
        let revision = effective(&spec, input);
        let artifact = codex_tools::ToolSchemaArtifact::new(vec![spec]);
        (
            artifact.responses_api_tools().expect("Responses tool JSON"),
            artifact.digest(),
            revision,
            definitions[0].description.clone(),
        )
    };
    let (wire, digest, revision, description) = representation(schema);
    let (object_wire, object_digest, object_revision, object_description) =
        representation(object_reordered);
    let (reordered_wire, reordered_digest, reordered_revision, reordered_description) =
        representation(reordered);

    let mut singleton = schema.clone();
    singleton["properties"]["tag"]["type"] = json!(["string"]);
    let (singleton_wire, singleton_digest, singleton_revision, singleton_description) =
        representation(&singleton);

    // The same input path must still distinguish real restrictions and keep
    // authored array ordering in literal data and composition/tuple positions.
    let mut changed = schema.clone();
    changed["properties"]["value"]["type"] = json!("integer");
    let (changed_wire, changed_digest, changed_revision, changed_description) =
        representation(&changed);
    let mut ordered = schema.clone();
    ordered["properties"]["value"]["default"] = json!({"required": ["b", "a"]});
    ordered["properties"]["value"]["enum"] = json!(["y", "x"]);
    ordered["properties"]["tag"]["anyOf"] = json!([{"type": "number"}, {"type": "string"}]);
    ordered["properties"]["other"]["prefixItems"] =
        json!([{"type": "number"}, {"type": "string"}]);
    let (_, _, _, ordered_description) = representation(&ordered);
    let mut reversed = ordered.clone();
    reversed["properties"]["value"]["default"]["required"] = json!(["a", "b"]);

    json!({
        "object_permutation": {
            "raw_source_distinct": raw_source_distinct,
            "wire_equal": same_wire(&wire, &object_wire),
            "digest_equal": digest == object_digest,
            "revision_equal": revision == object_revision,
            "declaration_equal": description == object_description,
        },
        "object_and_set_permutation": {
            "wire_equal": same_wire(&wire, &reordered_wire),
            "digest_equal": digest == reordered_digest,
            "revision_equal": revision == reordered_revision,
            "declaration_equal": description == reordered_description,
        },
        "singleton_type_spelling": {
            "wire_equal": same_wire(&wire, &singleton_wire),
            "digest_equal": digest == singleton_digest,
            "revision_equal": revision == singleton_revision,
            "declaration_equal": description == singleton_description,
        },
        "real_type_change": {
            "wire_distinct": !same_wire(&wire, &changed_wire),
            "digest_distinct": digest != changed_digest,
            "revision_distinct": revision != changed_revision,
            "declaration_distinct": description != changed_description,
        },
        "preservation": {
            "authoritative_fallback_delivered": description.contains("Authoritative input_schema")
                && description.contains(r#""dependentRequired":{"value":["other"]}"#)
                && description.contains("Read a record."),
            "literal_array_order": ordered_description.contains(r#""default":{"required":["b","a"]}"#)
                && ordered_description != representation(&reversed).3,
            "enum_order": ordered_description.contains(r#""enum":["y","x"]"#),
            "branch_order": ordered_description.contains(
                r#""anyOf":[{"type":"number"},{"type":"string"}]"#,
            ),
            "tuple_order": ordered_description.contains(
                r#""prefixItems":[{"type":"number"},{"type":"string"}]"#,
            ),
        },
    })
}

fn measure(iterations: usize, probe: impl Fn() -> usize) -> (usize, u128) {
    let mut invalidations = 0;
    let started = Instant::now();
    for _ in 0..iterations {
        invalidations += probe();
    }
    (invalidations, started.elapsed().as_nanos())
}

fn main() {
    let schema = json!({
        "type": "object",
        "properties": {
            "value": {"type": ["string", "null"]},
            "tag": {"type": "string"},
            "other": {"type": "string"},
        },
        "required": ["value", "tag"],
        "dependentRequired": {"value": ["other"]},
    });
    // Isolate object ordering before introducing set-valued array noise.
    let object_noise = Value::Object(
        schema
            .as_object()
            .expect("object")
            .iter()
            .rev()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    );
    let mut noise = object_noise.clone();
    noise["required"] = json!(["tag", "value"]);
    noise["properties"]["value"]["type"] = json!(["null", "string"]);
    let before = baseline(&schema);
    let before_noise = baseline(&noise);
    let after = tool(&schema);
    let after_noise = tool(&noise);
    let mut visibility = after.clone();
    if let ToolSpec::Function(tool) = &mut visibility {
        tool.defer_loading = Some(true);
    }

    let mut constraints = schema.clone();
    // {"value": null, "tag": "record"} fails the baseline dependency on
    // other but passes the changed schema; tag is already globally required.
    constraints["dependentRequired"] = json!({"value": ["tag"]});
    let mut literal = schema.clone();
    literal["properties"]["value"]["default"] = json!(["a", "b"]);
    let mut literal_reordered = literal.clone();
    literal_reordered["properties"]["value"]["default"] = json!(["b", "a"]);
    let mut output = after.clone();
    if let ToolSpec::Function(tool) = &mut output {
        tool.output_schema = Some(json!({"type": "string"}).into());
    }
    let mut guidance = after.clone();
    if let ToolSpec::Function(tool) = &mut guidance {
        tool.description
            .push_str(" Only use explicit record identifiers.");
    }
    let freeform = |definition: &str| {
        ToolSpec::Freeform(codex_tools::FreeformTool {
            name: "lookup".into(),
            description: "Raw record lookup".into(),
            format: codex_tools::FreeformToolFormat {
                r#type: "grammar".into(),
                syntax: "lark".into(),
                definition: definition.into(),
            },
        })
    };

    let ToolSpec::Function(member) = after.clone() else {
        unreachable!()
    };
    let mut sibling = member.clone();
    sibling.name = "sibling".into();
    let namespace = ToolSpec::Namespace(ResponsesApiNamespace {
        name: "records".into(),
        description: "Record operations".into(),
        tools: vec![
            ResponsesApiNamespaceTool::Function(member),
            ResponsesApiNamespaceTool::Function(sibling),
        ],
    });
    let mut changed_namespace = namespace.clone();
    if let ToolSpec::Namespace(namespace) = &mut changed_namespace {
        let ResponsesApiNamespaceTool::Function(sibling) = &mut namespace.tools[1];
        sibling.description.push_str(" Changed sibling.");
        namespace.tools.reverse();
    }
    let identity = ToolName::namespaced("records", "lookup");
    let sibling_isolated = namespace.effective_callable_contract(&identity, Some(&schema))
        == changed_namespace.effective_callable_contract(&identity, Some(&schema));
    let identity_isolated = namespace
        .effective_callable_contract(&ToolName::namespaced("wrong", "lookup"), Some(&schema))
        .is_none();
    let definitions = |schema: &Value| {
        codex_tools::collect_code_mode_tool_definitions_with_input_schemas(
            [&after],
            &HashMap::from([(ToolName::plain("lookup"), schema.clone())]),
        )
    };
    let mut changed_type = schema.clone();
    changed_type["properties"]["value"]["type"] = json!("integer");
    let declaration_refreshed =
        definitions(&schema)[0].description != definitions(&changed_type)[0].description;
    let meaningful_changes_detected = [
        effective(&after, &schema) != effective(&tool(&constraints), &constraints),
        effective(&tool(&literal), &literal)
            != effective(&tool(&literal_reordered), &literal_reordered),
        effective(&after, &schema) != effective(&output, &schema),
        effective(&after, &schema) != effective(&guidance, &schema),
        effective(&freeform("start: /a/"), &Value::Null)
            != effective(&freeform("start: /b/"), &Value::Null),
    ]
    .into_iter()
    .filter(|changed| *changed)
    .count();

    let baseline_probe = || {
        usize::from(
            black_box(before.callable_contract().to_string())
                != black_box(before_noise.callable_contract().to_string()),
        ) + usize::from(
            black_box(after.callable_contract().to_string())
                != black_box(visibility.callable_contract().to_string()),
        )
    };
    let candidate_probe = || {
        usize::from(
            black_box(effective(&after, &schema)) != black_box(effective(&after_noise, &noise)),
        ) + usize::from(
            black_box(effective(&after, &schema)) != black_box(effective(&visibility, &schema)),
        )
    };
    for _ in 0..20 {
        black_box(baseline_probe());
        black_box(candidate_probe());
    }

    const ITERATIONS: usize = 200;
    let rows = (0..3)
        .map(|repetition| {
            let (mut baseline_false_invalidations, mut baseline_ns) = (0, 0);
            let (mut candidate_false_invalidations, mut candidate_ns) = (0, 0);
            let baseline = || measure(ITERATIONS / 2, baseline_probe);
            let candidate = || measure(ITERATIONS / 2, candidate_probe);
            // Retain three 200-iteration rows while giving each arm both
            // positions within every row (ABBA or BAAB).
            let baseline_first = repetition % 2 == 0;
            for first in [baseline_first, !baseline_first] {
                let ((baseline_count, baseline_elapsed), (candidate_count, candidate_elapsed)) =
                    if first {
                        let baseline = baseline();
                        (baseline, candidate())
                    } else {
                        let candidate = candidate();
                        (baseline(), candidate)
                    };
                baseline_false_invalidations += baseline_count;
                baseline_ns += baseline_elapsed;
                candidate_false_invalidations += candidate_count;
                candidate_ns += candidate_elapsed;
            }
            json!({"repetition": repetition, "iterations": ITERATIONS,
            "baseline_false_invalidations": baseline_false_invalidations,
            "candidate_false_invalidations": candidate_false_invalidations,
            "baseline_ns": baseline_ns, "candidate_ns": candidate_ns,
            "meaningful_changes_detected": meaningful_changes_detected,
            "sibling_isolated": sibling_isolated, "identity_isolated": identity_isolated,
            "declaration_refreshed": declaration_refreshed})
        })
        .collect::<Vec<_>>();
    println!(
        "{}",
        json!({
            "workload": "effective-tool-contracts-v1",
            "rows": rows,
            "dependency_order": observe_dependency_order(&schema),
            "schema_presentation": observe_schema_presentation(&schema, &object_noise, &noise),
        })
    );
}
