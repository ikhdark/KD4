//! Owns combining several tool schemas into one without breaking references.

use serde_json::Value;
use serde_json::json;

pub(super) fn group_schema(members: Vec<(&str, &str, Value)>) -> Option<Value> {
    let mut variants = Vec::new();
    let mut names = Vec::new();
    for (index, (operation, description, mut arguments)) in members.into_iter().enumerate() {
        relocate_schema(
            &mut arguments,
            &format!("#/oneOf/{index}/properties/arguments"),
        )?;
        let fields = arguments.as_object_mut()?;
        let existing = fields.get("description").and_then(Value::as_str);
        fields.insert(
            "description".into(),
            json!(match existing {
                Some(existing) => format!("{description}\n{existing}"),
                None => description.to_string(),
            }),
        );
        names.push(json!(operation));
        variants.push(json!({
            "type": "object",
            "properties": {"operation": {"type": "string", "enum": [operation]}, "arguments": arguments},
            "required": ["operation", "arguments"], "additionalProperties": false,
        }));
    }
    Some(json!({
        "type": "object",
        "properties": {"operation": {"type": "string", "enum": names}, "arguments": {"type": "object"}},
        "required": ["operation", "arguments"], "additionalProperties": false, "oneOf": variants,
    }))
}

pub(super) fn merge_output_schemas(schemas: Vec<Value>) -> Option<Value> {
    let mut variants = Vec::new();
    for schema in schemas {
        if !variants.contains(&schema) {
            variants.push(schema);
        }
    }
    if variants.len() == 1 {
        return variants.pop();
    }
    for (index, schema) in variants.iter_mut().enumerate() {
        relocate_schema(schema, &format!("#/anyOf/{index}"))?;
    }
    (!variants.is_empty()).then(|| json!({"anyOf": variants}))
}

// Rebase references only in schema positions. Data and annotation values can
// contain objects spelled like schemas but must remain unchanged. Unknown
// vocabulary or resource identities keep the original tool contracts.
fn relocate_schema(schema: &mut Value, prefix: &str) -> Option<()> {
    let Some(fields) = schema.as_object_mut() else {
        return schema.is_boolean().then_some(());
    };
    for (key, value) in fields {
        match key.as_str() {
            "$ref" => {
                let original = value.as_str()?;
                if original != "#" && !original.starts_with("#/") {
                    return None;
                }
                *value = json!(format!("{prefix}{}", &original[1..]));
            }
            "properties" | "patternProperties" | "$defs" | "definitions" | "dependentSchemas" => {
                for child in value.as_object_mut()?.values_mut() {
                    relocate_schema(child, prefix)?;
                }
            }
            "dependencies" => {
                for child in value.as_object_mut()?.values_mut() {
                    if !child.is_array() {
                        relocate_schema(child, prefix)?;
                    }
                }
            }
            "anyOf" | "oneOf" | "allOf" | "prefixItems" => {
                for child in value.as_array_mut()? {
                    relocate_schema(child, prefix)?;
                }
            }
            "items" if value.is_array() => {
                for child in value.as_array_mut()? {
                    relocate_schema(child, prefix)?;
                }
            }
            "items"
            | "additionalItems"
            | "unevaluatedItems"
            | "contains"
            | "not"
            | "if"
            | "then"
            | "else"
            | "additionalProperties"
            | "unevaluatedProperties"
            | "propertyNames"
            | "contentSchema" => relocate_schema(value, prefix)?,
            "$comment" | "title" | "description" | "default" | "deprecated" | "readOnly"
            | "writeOnly" | "examples" | "type" | "const" | "enum" | "multipleOf" | "maximum"
            | "exclusiveMaximum" | "minimum" | "exclusiveMinimum" | "maxLength" | "minLength"
            | "pattern" | "maxItems" | "minItems" | "uniqueItems" | "maxContains"
            | "minContains" | "maxProperties" | "minProperties" | "required"
            | "dependentRequired" | "format" | "contentEncoding" | "contentMediaType"
            | "encrypted" => {}
            // In particular, identities, explicit dialects and dynamic
            // references cannot be moved by prefixing static pointers.
            _ => return None,
        }
    }
    Some(())
}
