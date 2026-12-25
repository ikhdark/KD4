//! Owns the canonical serialized form of a schema.

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::Value as JsonValue;

use super::JsonSchemaType;
use super::schema_type_from_str;

pub(crate) fn canonical_json(mut value: JsonValue) -> JsonValue {
    value.sort_all_objects();
    value
}

pub(super) fn serialize_canonical_literal<T: Serialize, S: serde::Serializer>(
    value: &T,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    canonical_json(serde_json::to_value(value).map_err(serde::ser::Error::custom)?)
        .serialize(serializer)
}

pub(super) fn serialize_required<S: serde::Serializer>(
    value: &Option<Vec<String>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut value = value.clone();
    if let Some(values) = &mut value
        && values.iter().collect::<BTreeSet<_>>().len() == values.len()
    {
        values.sort();
    }
    value.serialize(serializer)
}

pub(super) fn serialize_schema_type<S: serde::Serializer>(
    value: &Option<JsonSchemaType>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut value = serde_json::to_value(value).map_err(serde::ser::Error::custom)?;
    normalize_set_keyword(&mut value, true);
    value.serialize(serializer)
}

fn normalize_set_keyword(value: &mut JsonValue, is_type: bool) {
    if let JsonValue::Array(values) = value {
        let valid = !is_type || !values.is_empty();
        let names = values
            .iter()
            .filter_map(JsonValue::as_str)
            .collect::<BTreeSet<_>>();
        if valid
            && names.len() == values.len()
            && (!is_type
                || names
                    .iter()
                    .all(|name| schema_type_from_str(name).is_some()))
        {
            if is_type && values.len() == 1 {
                // A one-element type union asserts exactly the scalar type.
                if let Some(single) = values.pop() {
                    *value = single;
                }
            } else {
                values.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
            }
        }
    }
}

/// Normalize schema keywords only at schema positions. Literal arrays and
/// composition branch order remain authoritative.
pub(crate) fn canonical_schema(mut value: JsonValue) -> JsonValue {
    normalize_schema_keywords(&mut value);
    // Sort the complete tree once instead of rebuilding every subtree at each ancestor.
    canonical_json(value)
}

fn normalize_schema_keywords(value: &mut JsonValue) {
    if let JsonValue::Object(map) = value {
        for keyword in ["required", "type"] {
            if let Some(value) = map.get_mut(keyword) {
                normalize_set_keyword(value, keyword == "type");
            }
        }
        // Property dependencies are sets of required names, not ordered
        // declarations. Legacy dependencies can also contain full subschemas.
        if let Some(JsonValue::Object(entries)) = map.get_mut("dependentRequired") {
            for names in entries.values_mut() {
                normalize_set_keyword(names, /*is_type*/ false);
            }
        }
        if let Some(JsonValue::Object(entries)) = map.get_mut("dependencies") {
            for dependency in entries.values_mut() {
                match dependency {
                    JsonValue::Array(_) => normalize_set_keyword(dependency, /*is_type*/ false),
                    JsonValue::Object(_) => {
                        normalize_schema_keywords(dependency);
                    }
                    _ => {}
                }
            }
        }
        for keyword in [
            "properties",
            "patternProperties",
            "$defs",
            "definitions",
            "dependentSchemas",
        ] {
            if let Some(JsonValue::Object(children)) = map.get_mut(keyword) {
                for child in children.values_mut() {
                    normalize_schema_keywords(child);
                }
            }
        }
        for keyword in [
            "items",
            "prefixItems",
            "additionalProperties",
            "additionalItems",
            "anyOf",
            "oneOf",
            "allOf",
            "not",
            "if",
            "then",
            "else",
            "contains",
            "propertyNames",
            "unevaluatedProperties",
            "unevaluatedItems",
        ] {
            if let Some(child) = map.get_mut(keyword) {
                if let JsonValue::Array(children) = child {
                    for child in children {
                        normalize_schema_keywords(child);
                    }
                } else {
                    normalize_schema_keywords(child);
                }
            }
        }
    }
}
