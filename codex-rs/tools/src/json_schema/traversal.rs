//! Owns where a schema can contain another schema.

use serde_json::Value as JsonValue;

/// Every keyword whose value maps names to schemas. Entries of `dependencies`
/// can also be arrays of property names.
pub(crate) const VOCABULARY_TABLE_KEYS: [&str; 6] = [
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
    "dependencies",
];

/// Every keyword whose value is a schema or an array of schemas.
pub(crate) const VOCABULARY_CHILD_KEYS: [&str; 16] = [
    "items",
    "prefixItems",
    "additionalItems",
    "additionalProperties",
    "unevaluatedItems",
    "unevaluatedProperties",
    "contains",
    "propertyNames",
    CONTENT_SCHEMA_KEY,
    "not",
    "if",
    "then",
    "else",
    "allOf",
    "anyOf",
    "oneOf",
];

pub(super) const CONTENT_SCHEMA_KEY: &str = "contentSchema";

// The keys below are the subset that tool input schemas can represent.

pub(super) const NAMED_SCHEMA_TABLE_KEYS: [&str; 3] = ["properties", "$defs", "definitions"];

pub(super) const SINGLE_SCHEMA_KEYS: [&str; 2] = ["items", "additionalProperties"];

pub(super) const DEFINITION_TABLE_KEYS: [&str; 2] = ["$defs", "definitions"];

const SCHEMA_CHILD_KEYS: [&str; 4] = ["items", "anyOf", "oneOf", "allOf"];

pub(super) const COMPOSITION_SCHEMA_KEYS: [&str; 3] = ["anyOf", "oneOf", "allOf"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DefinitionTraversal {
    Include,
    Skip,
}

pub(super) fn for_each_schema_child(
    map: &serde_json::Map<String, JsonValue>,
    definition_traversal: DefinitionTraversal,
    visitor: &mut impl FnMut(&JsonValue),
) {
    if let Some(properties) = map.get("properties")
        && let Some(properties_map) = properties.as_object()
    {
        for value in properties_map.values() {
            visitor(value);
        }
    }

    for key in SCHEMA_CHILD_KEYS {
        if let Some(value) = map.get(key) {
            visitor(value);
        }
    }

    if let Some(additional_properties) = map.get("additionalProperties")
        && !matches!(additional_properties, JsonValue::Bool(_))
    {
        visitor(additional_properties);
    }

    if definition_traversal == DefinitionTraversal::Include {
        for key in DEFINITION_TABLE_KEYS {
            if let Some(definitions) = map.get(key)
                && let Some(definitions_map) = definitions.as_object()
            {
                for value in definitions_map.values() {
                    visitor(value);
                }
            }
        }
    }
}
