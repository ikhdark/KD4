//! The smallest accepted value to show in place of one a schema rejected.

use serde_json::Map;
use serde_json::Value;

const MAX_EXAMPLE_BYTES: usize = 320;
const MAX_DEPTH: usize = 6;
const PLACEHOLDER: &str = "text";

/// An example for the values at `pointers`, built from `node`, the schema that
/// rejected them. None unless the validator accepts it in those places, so a
/// constraint this builder does not know never yields a wrong example.
pub(super) fn accepted_example(
    validator: &jsonschema::Validator,
    schema: &Value,
    node: &Value,
    value: &Value,
    pointers: &[&str],
) -> Option<String> {
    let example = build(schema, node, 0)?;
    if !example.is_object() {
        return None;
    }
    let text = example.to_string();
    if text.len() > MAX_EXAMPLE_BYTES {
        return None;
    }
    let mut repaired = value.clone();
    for pointer in pointers {
        *repaired.pointer_mut(pointer)? = example.clone();
    }
    validator
        .iter_errors(&repaired)
        .all(|error| {
            let path = error.instance_path().as_str();
            // An error on a value that contains the example may be about it.
            !pointers.iter().any(|pointer| path.starts_with(pointer) || pointer.starts_with(path))
        })
        .then_some(text)
}

fn build(root: &Value, node: &Value, depth: usize) -> Option<Value> {
    if depth > MAX_DEPTH {
        return None;
    }
    if let Some(reference) = node.get("$ref") {
        return build(root, root.pointer(reference.as_str()?.strip_prefix('#')?)?, depth + 1);
    }
    if let Some(value) = node.get("const") {
        return Some(value.clone());
    }
    if let Some(values) = node.get("enum").and_then(Value::as_array) {
        return values.first().cloned();
    }
    let form = ["oneOf", "anyOf"]
        .iter()
        .find_map(|keyword| node.get(*keyword)?.as_array()?.first());
    let kind = match node.get("type") {
        Some(Value::Array(kinds)) => kinds.iter().filter_map(Value::as_str).find(|kind| *kind != "null"),
        kind => kind.and_then(Value::as_str),
    };
    if kind == Some("object") || node.get("properties").is_some() {
        let mut object = Map::new();
        for source in [Some(node), form].into_iter().flatten() {
            for name in source.get("required").and_then(Value::as_array).into_iter().flatten() {
                let name = name.as_str()?;
                let property = form
                    .and_then(|form| form.get("properties")?.get(name))
                    .or_else(|| node.get("properties")?.get(name))?;
                object.insert(name.to_string(), build(root, property, depth + 1)?);
            }
        }
        return Some(Value::Object(object));
    }
    if let Some(form) = form {
        return build(root, form, depth + 1);
    }
    match kind? {
        "string" if node.get("pattern").is_none() && node.get("format").is_none() => {
            Some(PLACEHOLDER.into())
        }
        "integer" | "number" => Some(node.get("minimum").cloned().unwrap_or_else(|| 1.into())),
        "boolean" => Some(true.into()),
        "array" if node["minItems"].as_u64().unwrap_or(0) == 0 && depth > 1 => Some(Value::Array(Vec::new())),
        "array" => Some(Value::Array(vec![build(root, node.get("items")?, depth + 1)?])),
        _ => None,
    }
}
