use serde_json::Value as JsonValue;
use std::collections::HashSet;
use std::io::Write;

mod aliases;
mod keywords;

pub use aliases::hoist_shared_fragments;
use keywords::annotate_schema_constraints;
use keywords::render_json_schema_array;
use keywords::render_json_schema_object;
use keywords::render_json_schema_type_keyword;

/// Smallest rendered shape worth replacing with a named alias. Below this the
/// alias name and its declaration cost more than the repetition they remove.
const FRAGMENT_HOIST_MIN_BYTES: usize = 160;

fn fragment_body(mut rendered: &str) -> &str {
    while let Some((_, body)) = rendered.strip_prefix("/* ").and_then(|text| text.split_once(" */ ")) {
        rendered = body;
    }
    rendered
}

fn is_shared_fragment_candidate(rendered: &str) -> bool {
    rendered.len() >= FRAGMENT_HOIST_MIN_BYTES
        || rendered.starts_with("number /*")
        || rendered.starts_with("(number | bigint) /*")
}

pub fn render_json_schema_to_typescript(schema: &JsonValue) -> String {
    render_with_budget(schema, &mut RenderBudget::default())
}

/// Renders the schema and reports the shapes rendered along the way.
///
/// A `$ref` target is re-rendered at every use site, and generated schemas also
/// inline the same shape at several sites without a reference. Reporting the
/// rendered shapes lets the declaration builder describe a repeated shape once
/// through [`hoist_shared_fragments`] instead of repeating it verbatim.
pub fn render_json_schema_to_typescript_recording(schema: &JsonValue) -> (String, SharedFragments) {
    let mut budget = RenderBudget { fragment_bytes: 128 * 1024, ..RenderBudget::default() };
    let rendered = render_with_budget(schema, &mut budget);
    (
        rendered,
        SharedFragments {
            candidates: std::mem::take(&mut budget.fragments),
            incomplete: budget.incomplete,
        },
    )
}

fn render_with_budget(schema: &JsonValue, budget: &mut RenderBudget) -> String {
    render_json_schema_to_typescript_inner(schema, schema, budget).unwrap_or_else(|()| {
        budget.incomplete = true;
        "unknown /* schema projection incomplete: rendering limit reached */".to_string()
    })
}

/// Rendered shapes observed while projecting one schema, with any name hint
/// recovered from the reference that produced them.
#[derive(Default)]
pub struct SharedFragments {
    candidates: Vec<(Option<String>, String)>,
    pub incomplete: bool,
}

// Bound traversal before expanding references, and account for intermediate strings
// as well as the final output. A DAG can expand exponentially without any cycles.
struct RenderBudget {
    incomplete: bool,
    active_refs: HashSet<String>,
    fragments: Vec<(Option<String>, String)>,
    fragment_bytes: usize,
    nodes: usize,
    depth: usize,
    bytes: usize,
}

impl Default for RenderBudget {
    fn default() -> Self {
        Self {
            incomplete: false,
            active_refs: HashSet::new(),
            fragments: Vec::new(),
            fragment_bytes: 0,
            nodes: 1024,
            depth: 0,
            bytes: 128 * 1024,
        }
    }
}

impl RenderBudget {
    fn record_fragment(&mut self, rendered: &str) {
        if !is_shared_fragment_candidate(rendered) {
            return;
        }
        // Hoist the type separately from its position-specific annotation.
        // The comment stays at each use site in the projected contract.
        let rendered = fragment_body(rendered);
        if !is_shared_fragment_candidate(rendered) {
            return;
        }
        let cost = rendered.len().saturating_add(std::mem::size_of::<(Option<String>, String)>());
        if let Some(remaining) = self.fragment_bytes.checked_sub(cost) {
            self.fragment_bytes = remaining;
            self.fragments.push((None, rendered.to_owned()));
        }
    }

    fn spend(&mut self, bytes: usize) -> Result<(), ()> {
        self.bytes = self.bytes.checked_sub(bytes).ok_or(())?;
        Ok(())
    }
}

type Rendered = Result<String, ()>;

struct PositionOutput {
    available_bytes: usize,
    object_over_budget: bool,
}

const NESTED_RESOURCE_UNKNOWN: &str =
    "unknown /* schema projection incomplete: nested $id resource not projected */";

fn render_json_schema_to_typescript_inner(
    schema: &JsonValue,
    root: &JsonValue,
    budget: &mut RenderBudget,
) -> Rendered {
    render_schema_position(schema, root, budget, true)
}

fn render_schema_position(
    schema: &JsonValue,
    root: &JsonValue,
    budget: &mut RenderBudget,
    include_description: bool,
) -> Rendered {
    let available_bytes = budget.bytes;
    budget.nodes = budget.nodes.checked_sub(1).ok_or(())?;
    if budget.depth >= 64 {
        return Err(());
    }
    budget.depth += 1;
    let mut output = PositionOutput {
        available_bytes,
        object_over_budget: false,
    };
    let rendered = render_schema(schema, root, budget, &mut output);
    budget.depth -= 1;
    let mut rendered = rendered?;
    if output.object_over_budget {
        return Err(());
    }
    if include_description
        && let Some(description) = schema
            .get("description")
            .and_then(JsonValue::as_str)
            .map(str::trim)
        && !description.is_empty()
    {
        let remaining = available_bytes.checked_sub(rendered.len()).ok_or(())?;
        // Only a reference's already-rendered leading annotation can
        // duplicate this position. A child comment or quoted value cannot.
        if schema.get("$ref").is_none() || strip_description_prefix(&rendered, description).is_none() {
            let comment_len = bounded_block_comment_len(description, remaining.saturating_sub(1))?;
            remaining.checked_sub(comment_len + 1).ok_or(())?;
            rendered = format!("/* {} */ {rendered}", sanitize_comment(description));
        }
    }
    // Children have already charged their rendered bytes. The enclosing shape
    // contains those same bytes; charge its final size once, not once per depth.
    budget.bytes = available_bytes.checked_sub(rendered.len()).ok_or(())?;
    budget.record_fragment(&rendered);
    Ok(rendered)
}

fn render_schema(
    schema: &JsonValue,
    root: &JsonValue,
    budget: &mut RenderBudget,
    output: &mut PositionOutput,
) -> Rendered {
    // A nested resource has its own reference identity. Until resource resolution
    // is supported, never resolve its fragments against the enclosing document.
    if !std::ptr::eq(schema, root) && schema.get("$id").and_then(JsonValue::as_str).is_some() {
        budget.incomplete = true;
        return Ok(NESTED_RESOURCE_UNKNOWN.to_string());
    }
    match schema {
        JsonValue::Bool(true) => Ok("unknown".to_string()),
        JsonValue::Bool(false) => Ok("never".to_string()),
        JsonValue::Object(map) => {
            let mut constraints = Vec::new();
            if let Some(reference) = map.get("$ref").and_then(JsonValue::as_str) {
                let rendered = render_local_schema_ref(reference, root, budget)?;
                let dialect = root
                    .get("$schema")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                if dialect.contains("2019-09") || dialect.contains("2020-12") {
                    constraints.push(rendered);
                } else {
                    // Preserve the existing Reference Object behavior for older or
                    // unspecified dialects; do not silently claim to cover siblings.
                    // Include validation-only siblings too: a referenced type
                    // need not be restated beside its bounds. Otherwise those
                    // constraints silently bypass authoritative-schema recovery.
                    let has_siblings = map.keys().any(|key| {
                        matches!(
                            key.as_str(),
                            "type"
                                | "properties"
                                | "required"
                                | "additionalProperties"
                                | "items"
                                | "prefixItems"
                                | "const"
                                | "enum"
                                | "allOf"
                                | "anyOf"
                                | "oneOf"
                                | "minimum"
                                | "maximum"
                                | "exclusiveMinimum"
                                | "exclusiveMaximum"
                                | "multipleOf"
                                | "pattern"
                                | "minLength"
                                | "maxLength"
                                | "format"
                                | "minItems"
                                | "maxItems"
                                | "additionalItems"
                                | "not"
                                | "if"
                                | "then"
                                | "else"
                                | "$dynamicRef"
                                | "$recursiveRef"
                                | "uniqueItems"
                                | "contains"
                                | "minContains"
                                | "maxContains"
                                | "unevaluatedItems"
                                | "minProperties"
                                | "maxProperties"
                                | "patternProperties"
                                | "propertyNames"
                                | "unevaluatedProperties"
                                | "dependentRequired"
                                | "dependentSchemas"
                                | "dependencies"
                        )
                    });
                    return Ok(if dialect.is_empty() && has_siblings {
                        budget.incomplete = true;
                        format!(
                            "{rendered} /* $ref siblings not projected: schema dialect unspecified */"
                        )
                    } else {
                        rendered
                    });
                }
            }

            if let Some(value) = map.get("const") {
                constraints.push(render_bounded_literal(value, budget)?);
            }

            if let Some(values) = map.get("enum").and_then(JsonValue::as_array) {
                let rendered = values
                    .iter()
                    .map(|value| render_bounded_literal(value, budget))
                    .collect::<Result<Vec<_>, _>>()?;
                constraints.push(if rendered.is_empty() {
                    "never".to_string()
                } else {
                    rendered.join(" | ")
                });
            }

            for key in ["anyOf", "oneOf"] {
                if let Some(variants) = map.get(key).and_then(JsonValue::as_array) {
                    let rendered = variants
                        .iter()
                        .map(|variant| {
                            render_json_schema_to_typescript_inner(variant, root, budget)
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    constraints.push(if rendered.is_empty() {
                        "never".to_string()
                    } else {
                        rendered.join(" | ")
                    });
                }
            }

            if let Some(variants) = map.get("allOf").and_then(JsonValue::as_array) {
                for variant in variants {
                    constraints.push(render_json_schema_to_typescript_inner(
                        variant, root, budget,
                    )?);
                }
            }

            let mut base = None;
            if let Some(schema_type) = map.get("type") {
                if let Some(types) = schema_type.as_array() {
                    if types.len() > budget.nodes {
                        return Err(());
                    }
                    let rendered = types
                        .iter()
                        .filter_map(JsonValue::as_str)
                        .map(|schema_type| {
                            render_json_schema_type_keyword(
                                map,
                                schema_type,
                                root,
                                budget,
                                output,
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    if !rendered.is_empty() {
                        base = Some(rendered.join(" | "));
                    }
                }

                if let Some(schema_type) = schema_type.as_str() {
                    // Avoid redundant `string & "literal"` declarations while
                    // retaining structural and numeric constraints beside literals.
                    let implied = |value: &JsonValue| {
                        matches!(schema_type,
                        "string" if value.is_string())
                            || matches!(schema_type,
                        "boolean" if value.is_boolean())
                            || matches!(schema_type,
                        "null" if value.is_null())
                    };
                    let literal_implies_type = map.get("const").is_some_and(implied)
                        || map
                            .get("enum")
                            .and_then(JsonValue::as_array)
                            .is_some_and(|values| !values.is_empty() && values.iter().all(implied));
                    if !literal_implies_type {
                        base = Some(render_json_schema_type_keyword(
                            map,
                            schema_type,
                            root,
                            budget,
                            output,
                        )?);
                    }
                }
            } else {
                let has_object = [
                    "properties",
                    "additionalProperties",
                    "required",
                    "patternProperties",
                ]
                .iter()
                .any(|key| map.contains_key(*key));
                let has_array = ["items", "prefixItems", "minItems", "maxItems"]
                    .iter()
                    .any(|key| map.contains_key(*key));
                if has_object || has_array {
                    // Applicator keywords constrain only their own instance type.
                    // Retain the other JSON types, including inside compositions.
                    let object = render_json_schema_object(map, root, budget, output)?;
                    let array = render_json_schema_array(map, root, budget)?;
                    base = Some(format!(
                        "string | (number | bigint) | boolean | null | {array} | {object}"
                    ));
                }
            }
            if let Some(base) = base {
                constraints.insert(0, base);
            }
            let rendered = match constraints.len() {
                0 => "unknown".to_string(),
                1 if !map.contains_key("allOf") => constraints.remove(0),
                _ => constraints
                    .into_iter()
                    .map(|part| format!("({part})"))
                    .collect::<Vec<_>>()
                    .join(" & "),
            };
            annotate_schema_constraints(rendered, map, budget)
        }
        _ => Ok("unknown".to_string()),
    }
}

fn render_local_schema_ref(
    reference: &str,
    root: &JsonValue,
    budget: &mut RenderBudget,
) -> Rendered {
    budget.spend(reference.len())?;
    let Some(pointer) = reference.strip_prefix('#') else {
        budget.incomplete = true;
        return Ok("unknown /* external $ref not projected */".to_string());
    };
    let Some(pointer) = decode_schema_fragment(pointer) else {
        budget.incomplete = true;
        return Ok("unknown /* invalid $ref URI fragment */".to_string());
    };
    if !pointer.is_empty() && !pointer.starts_with('/') {
        budget.incomplete = true;
        return Ok("unknown /* unresolved $ref */".to_string());
    }
    let mut target = root;
    // Walk one escaped token at a time so pointers cannot skip over a resource
    // boundary into a descendant that no longer contains the ancestor's $id.
    for token in pointer.split('/').skip(1) {
        budget.nodes = budget.nodes.checked_sub(1).ok_or(())?;
        if !std::ptr::eq(target, root) && target.get("$id").and_then(JsonValue::as_str).is_some() {
            budget.incomplete = true;
            return Ok(NESTED_RESOURCE_UNKNOWN.to_string());
        }
        let Some(next) = target.pointer(&format!("/{token}")) else {
            budget.incomplete = true;
            return Ok("unknown /* unresolved $ref */".to_string());
        };
        target = next;
    }
    if !budget.active_refs.insert(pointer.clone()) {
        budget.incomplete = true;
        return Ok("unknown /* recursive $ref */".to_string());
    }
    let before = budget.fragments.len();
    let rendered = render_json_schema_to_typescript_inner(target, root, budget);
    budget.active_refs.remove(&pointer);
    // Attach the reference hint to the target's recorded shape, without
    // retaining a second subtree copy just for its name.
    if budget.fragments.len() > before
        && let Ok(rendered) = &rendered
        && let Some(name) = pointer.rsplit('/').next().filter(|name| !name.is_empty())
        && let Some((hint, candidate)) = budget.fragments.last_mut()
        && hint.is_none()
        && candidate == fragment_body(rendered)
        && let Some(remaining) = budget.fragment_bytes.checked_sub(name.len())
    {
        budget.fragment_bytes = remaining;
        *hint = Some(name.to_owned());
    }
    rendered
}

fn decode_schema_fragment(fragment: &str) -> Option<String> {
    let mut decoded = Vec::with_capacity(fragment.len());
    let mut bytes = fragment.bytes();
    while let Some(byte) = bytes.next() {
        decoded.push(if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            (high * 16 + low) as u8
        } else {
            byte
        });
    }
    String::from_utf8(decoded).ok()
}

fn render_bounded_literal(value: &JsonValue, budget: &mut RenderBudget) -> Rendered {
    bound_literal_traversal(value, budget)?;
    // Stop serialization before a large literal is copied, without reserving the
    // whole output allowance for each ordinary enum member.
    let mut writer = BoundedLiteralWriter {
        bytes: Vec::new(),
        limit: budget.bytes,
    };
    write_typescript_literal(value, &mut writer).map_err(|_| ())?;
    budget.spend(writer.bytes.len().max(1))?;
    String::from_utf8(writer.bytes).map_err(|_| ())
}

fn bound_literal_traversal(value: &JsonValue, budget: &mut RenderBudget) -> Result<(), ()> {
    budget.nodes = budget.nodes.checked_sub(1).ok_or(())?;
    if budget.depth >= 64 {
        return Err(());
    }
    budget.depth += 1;
    let result = match value {
        JsonValue::Array(values) => values
            .iter()
            .try_for_each(|value| bound_literal_traversal(value, budget)),
        JsonValue::Object(values) => {
            // Structural TS object types cannot enforce all constant-object
            // semantics (notably extra keys). Keep the authoritative schema.
            budget.incomplete = true;
            values.values().try_for_each(|value| bound_literal_traversal(value, budget))
        }
        _ => Ok(()),
    };
    budget.depth -= 1;
    result
}

struct BoundedLiteralWriter {
    bytes: Vec<u8>,
    limit: usize,
}

fn write_typescript_literal(value: &JsonValue, writer: &mut BoundedLiteralWriter) -> std::io::Result<()> {
    match value {
        JsonValue::Number(number) if number.as_i64().is_some_and(|number| number.unsigned_abs() > 9_007_199_254_740_991)
            || number.as_u64().is_some_and(|number| number > 9_007_199_254_740_991) => write!(writer, "{number}n"),
        JsonValue::Array(values) => {
            writer.write_all(b"[")?;
            for (index, value) in values.iter().enumerate() {
                if index != 0 { writer.write_all(b",")?; }
                write_typescript_literal(value, writer)?;
            }
            writer.write_all(b"]")
        }
        JsonValue::Object(values) => {
            if values.is_empty() { return writer.write_all(b"Record<string, never>"); }
            writer.write_all(b"{")?;
            for (index, (key, value)) in values.iter().enumerate() {
                if index != 0 { writer.write_all(b",")?; }
                serde_json::to_writer(&mut *writer, key).map_err(std::io::Error::other)?;
                writer.write_all(b":")?;
                write_typescript_literal(value, writer)?;
            }
            writer.write_all(b"}")
        }
        _ => serde_json::to_writer(writer, value).map_err(std::io::Error::other),
    }
}

impl std::io::Write for BoundedLiteralWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(std::io::Error::other("schema rendering limit reached"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn bounded_block_comment_len(value: &str, limit: usize) -> Result<usize, ()> {
    let remaining = limit
        .checked_sub("/*  */".len())
        .and_then(|remaining| remaining.checked_sub(value.len()))
        .ok_or(())?;
    // Newlines change to a single ASCII byte. Only escaping */ adds bytes,
    // and the two-byte delimiter cannot overlap itself.
    let remaining = value
        .match_indices("*/")
        .try_fold(remaining, |remaining, _| remaining.checked_sub(1))
        .ok_or(())?;
    Ok(limit - remaining)
}

fn strip_description_prefix<'a>(rendered: &'a str, description: &str) -> Option<&'a str> {
    let mut content = rendered.strip_prefix("/* ")?.chars();
    for expected in sanitized_comment_chars(description.trim()) {
        if content.next() != Some(expected) {
            return None;
        }
    }
    content.as_str().strip_prefix(" */ ")
}

fn sanitize_comment(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    output.extend(sanitized_comment_chars(value));
    output
}

// Keep schema-controlled text within one generated block comment.
fn sanitized_comment_chars(value: &str) -> impl Iterator<Item = char> + '_ {
    let mut previous = None;
    value.chars().flat_map(move |ch| {
        let escape = (previous == Some('*') && ch == '/').then_some(' ');
        previous = Some(ch);
        let ch = if matches!(ch, '\n' | '\r') { ' ' } else { ch };
        escape.into_iter().chain(std::iter::once(ch))
    })
}
