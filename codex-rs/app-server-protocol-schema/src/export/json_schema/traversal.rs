//! Owns which JSON Schema keywords hold child schemas and how references name them.

use std::borrow::Cow;

use serde_json::Value;

pub(super) const SCHEMA_MAP_KEYWORDS: &[&str] = &[
    "properties", "patternProperties", "dependentSchemas", "dependencies",
];

pub(super) const SCHEMA_VALUE_KEYWORDS: &[&str] = &[
    "items", "additionalItems", "additionalProperties", "contains", "propertyNames",
    "not", "if", "then", "else", "unevaluatedProperties", "unevaluatedItems",
    "contentSchema", "schema", "allOf", "anyOf", "oneOf", "prefixItems",
];

/// Visit only schema-valued keywords; annotation values are opaque instances.
pub(in crate::export) fn for_each_schema_child(value: &Value, include_definitions: bool, visit: &mut impl FnMut(&Value)) {
    let Some(map) = value.as_object() else { return; };
    for key in SCHEMA_MAP_KEYWORDS {
        if let Some(children) = map.get(*key).and_then(Value::as_object) {
            for child in children.values() { visit(child); }
        }
    }
    for key in SCHEMA_VALUE_KEYWORDS {
        if let Some(child) = map.get(*key) {
            if let Some(children) = child.as_array() {
                for child in children { visit(child); }
            } else { visit(child); }
        }
    }
    if include_definitions {
        for key in ["definitions", "$defs"] {
            if let Some(children) = map.get(key).and_then(Value::as_object) {
                for (name, child) in children {
                    if name == "v2" {
                        if let Some(namespace) = child.as_object() {
                            for child in namespace.values() { visit(child); }
                        }
                    } else { visit(child); }
                }
            }
        }
    }
}

pub(in crate::export) fn for_each_schema_child_mut(value: &mut Value, include_definitions: bool, visit: &mut impl FnMut(&mut Value)) {
    let Some(map) = value.as_object_mut() else { return; };
    for key in SCHEMA_MAP_KEYWORDS {
        if let Some(children) = map.get_mut(*key).and_then(Value::as_object_mut) {
            for child in children.values_mut() { visit(child); }
        }
    }
    for key in SCHEMA_VALUE_KEYWORDS {
        if let Some(child) = map.get_mut(*key) {
            if let Some(children) = child.as_array_mut() {
                for child in children { visit(child); }
            } else { visit(child); }
        }
    }
    if include_definitions {
        for key in ["definitions", "$defs"] {
            if let Some(children) = map.get_mut(key).and_then(Value::as_object_mut) {
                for (name, child) in children {
                    if name == "v2" {
                        if let Some(namespace) = child.as_object_mut() {
                            for child in namespace.values_mut() { visit(child); }
                        }
                    } else { visit(child); }
                }
            }
        }
    }
}

/// Decode the owning definition token, retaining any pointer tail for full validation.
pub(in crate::export) fn local_definition_name<'a>(
    reference: &'a str,
    definitions_key: &str,
) -> Option<Cow<'a, str>> {
    let suffix = reference
        .strip_prefix("#/")?
        .strip_prefix(definitions_key)?
        .strip_prefix('/')?;
    let token = suffix.split('/').next()?;
    if !token.contains('~') {
        return Some(Cow::Borrowed(token));
    }
    let mut chars = token.chars();
    let mut decoded = String::with_capacity(token.len());
    while let Some(ch) = chars.next() {
        if ch == '~' {
            decoded.push(match chars.next()? {
                '0' => '~',
                '1' => '/',
                _ => return None,
            });
        } else {
            decoded.push(ch);
        }
    }
    Some(Cow::Owned(decoded))
}
