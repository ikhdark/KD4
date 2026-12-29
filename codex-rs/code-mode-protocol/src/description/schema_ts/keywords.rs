use codex_protocol::nonblank_text::NONBLANK_TEXT_SCHEMA_PATTERN;
use serde_json::Value as JsonValue;
use std::collections::HashSet;

use crate::description::identifiers::normalize_code_mode_identifier;
use super::PositionOutput;
use super::RenderBudget;
use super::Rendered;
use super::literals::EMPTY_OBJECT;
use super::render_bounded_literal;
use super::render_json_schema_to_typescript_inner;
use super::render_schema_position;
use super::sanitize_comment;
use super::strip_description_prefix;

const STRING_KEYWORDS: &[&str] = &["pattern", "minLength", "maxLength", "format"];
const NUMERIC_KEYWORDS: &[&str] = &[
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
];
const UNPROJECTED_KEYWORDS: &[&str] = &[
    "not",
    "if",
    "then",
    "else",
    "$dynamicRef",
    "$recursiveRef",
    "uniqueItems",
    "contains",
    "minContains",
    "maxContains",
    "unevaluatedItems",
    "minProperties",
    "maxProperties",
    "propertyNames",
    "unevaluatedProperties",
    "dependentRequired",
    "dependentSchemas",
    "dependencies",
];

// Keep validation-only siblings in sync with the projection's annotation lists.
// The default annotation alone is not a validation constraint.
pub(super) fn has_validation_siblings(map: &serde_json::Map<String, JsonValue>) -> bool {
    map.keys().any(|key| {
        let key = key.as_str();
        matches!(
            key,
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
                | "minItems"
                | "maxItems"
                | "additionalItems"
                | "patternProperties"
        ) || STRING_KEYWORDS.contains(&key)
            || NUMERIC_KEYWORDS.contains(&key)
            || UNPROJECTED_KEYWORDS.contains(&key)
    })
}

pub(super) fn annotate_schema_constraints(
    rendered: String,
    map: &serde_json::Map<String, JsonValue>,
    budget: &mut RenderBudget,
) -> Rendered {
    let mut annotations = Vec::new();
    for &keyword in STRING_KEYWORDS {
        if let Some(value) = map.get(keyword) {
            if keyword == "pattern" && value.as_str() == Some(NONBLANK_TEXT_SCHEMA_PATTERN) {
                annotations.push("nonblank".to_string());
                continue;
            }
            let value = sanitize_comment(&render_bounded_literal(value, budget)?);
            annotations.push(format!("{keyword}: {value}"));
        }
    }
    if let Some(value) = map.get("default") {
        let value = sanitize_comment(&render_bounded_literal(value, budget)?);
        annotations.push(format!(
            "default annotation: {value}; not automatically applied on omission"
        ));
    }
    if !map.contains_key("type") {
        for &keyword in NUMERIC_KEYWORDS {
            if let Some(value) = map.get(keyword) {
                let value = sanitize_comment(&render_bounded_literal(value, budget)?);
                annotations.push(format!("{keyword} (numbers only): {value}"));
            }
        }
    }
    if map.contains_key("oneOf") {
        annotations.push("oneOf: exactly one branch must match".to_string());
    }
    // These constraints are not expressible by the current structural
    // projection. Preserve the authoritative schema through the existing
    // incomplete-projection recovery path rather than silently dropping them.
    for &keyword in UNPROJECTED_KEYWORDS {
        if map.contains_key(keyword) {
            budget.incomplete = true;
            annotations.push(format!("unprojected keyword: {keyword}"));
        }
    }
    Ok(if annotations.is_empty() {
        rendered
    } else {
        format!("{rendered} /* {} */", annotations.join("; "))
    })
}

pub(super) fn render_json_schema_type_keyword(
    map: &serde_json::Map<String, JsonValue>,
    schema_type: &str,
    root: &JsonValue,
    budget: &mut RenderBudget,
    output: &mut PositionOutput,
) -> Rendered {
    Ok(match schema_type {
        "string" => "string".to_string(),
        "number" | "integer" => render_numeric_schema(map, root, schema_type == "integer", budget),
        "boolean" => "boolean".to_string(),
        "null" => "null".to_string(),
        "array" => return render_json_schema_array(map, root, budget),
        "object" => return render_json_schema_object(map, root, budget, output),
        _ => "unknown".to_string(),
    })
}

fn render_numeric_schema(
    map: &serde_json::Map<String, JsonValue>,
    root: &JsonValue,
    integer: bool,
    budget: &mut RenderBudget,
) -> String {
    let draft4 = root.get("$schema").and_then(JsonValue::as_str).is_some_and(|dialect| {
        matches!(dialect.trim_end_matches('#'),
            "http://json-schema.org/draft-04/schema" | "https://json-schema.org/draft-04/schema")
    });
    if !draft4 && ["exclusiveMinimum", "exclusiveMaximum"]
        .iter().any(|key| map.get(*key).is_some_and(JsonValue::is_boolean))
    {
        budget.incomplete = true;
    }
    let safe_integer = crate::MAX_JS_SAFE_INTEGER as f64;
    let safe = map
        .get("minimum")
        .or_else(|| map.get("exclusiveMinimum"))
        .and_then(JsonValue::as_f64)
        .is_some_and(|bound| bound >= -safe_integer)
        && map
            .get("maximum")
            .or_else(|| map.get("exclusiveMaximum"))
            .and_then(JsonValue::as_f64)
            .is_some_and(|bound| bound <= safe_integer);
    // `number` includes integral JSON lexemes too. The lossless decoder uses
    // BigInt for unsafe integers regardless of the provider's schema label.
    let numeric_type = if !safe {
        "(number | bigint)"
    } else {
        "number"
    };
    let mut constraints = Vec::new();
    if integer {
        constraints.push("integer".to_string());
    }
    for &keyword in NUMERIC_KEYWORDS {
        if let Some(value) = map.get(keyword).filter(|value| value.is_number()) {
            let label = match (draft4, keyword) {
                (true, "minimum") if map.get("exclusiveMinimum").and_then(JsonValue::as_bool) == Some(true) =>
                    "exclusiveMinimum",
                (true, "maximum") if map.get("exclusiveMaximum").and_then(JsonValue::as_bool) == Some(true) =>
                    "exclusiveMaximum",
                _ => keyword,
            };
            constraints.push(format!("{label}: {value}"));
        }
    }
    if constraints.is_empty() {
        numeric_type.to_string()
    } else {
        format!("{numeric_type} /* {} */", constraints.join("; "))
    }
}

pub(super) fn render_json_schema_array(
    map: &serde_json::Map<String, JsonValue>,
    root: &JsonValue,
    budget: &mut RenderBudget,
) -> Rendered {
    let minimum = map.get("minItems").and_then(JsonValue::as_u64).unwrap_or(0);
    let maximum = map.get("maxItems").and_then(JsonValue::as_u64);
    if maximum.is_some_and(|maximum| maximum < minimum) {
        return Ok("never".to_string());
    }
    // Draft-06/07 and 2019-09 apply schema-valued `items` to every element. Their
    // unknown `prefixItems` must not turn that constraint into a tail-only rule.
    let legacy_items = root
        .get("$schema")
        .and_then(JsonValue::as_str)
        .is_some_and(|dialect| {
            matches!(
                dialect.trim_end_matches('#'),
                "http://json-schema.org/draft-06/schema"
                    | "https://json-schema.org/draft-06/schema"
                    | "http://json-schema.org/draft-07/schema"
                    | "https://json-schema.org/draft-07/schema"
                    | "http://json-schema.org/draft/2019-09/schema"
                    | "https://json-schema.org/draft/2019-09/schema"
            )
        });
    let has_prefix_items = !legacy_items && map.contains_key("prefixItems");
    // `items: [...]` is the tuple spelling used by older schema drafts.
    let prefix = has_prefix_items
        .then(|| map.get("prefixItems"))
        .flatten()
        .and_then(JsonValue::as_array)
        .or_else(|| map.get("items").and_then(JsonValue::as_array));
    let trailing = if has_prefix_items {
        map.get("items")
    } else if prefix.is_some() {
        map.get("additionalItems")
    } else {
        map.get("items")
    }
    .unwrap_or(&JsonValue::Bool(true));
    let rendered = if let Some(prefix) = prefix {
        if trailing == &JsonValue::Bool(false) && minimum > prefix.len() as u64 {
            return Ok("never".to_string());
        }
        let mut parts = Vec::new();
        for (index, item) in prefix.iter().enumerate() {
            if maximum.is_some_and(|maximum| index as u64 >= maximum) {
                break;
            }
            let part = render_json_schema_to_typescript_inner(item, root, budget)?;
            parts.push(if (index as u64) < minimum {
                part
            } else {
                format!("({part})?")
            });
        }
        if trailing != &JsonValue::Bool(false)
            && maximum.is_none_or(|maximum| maximum > prefix.len() as u64)
        {
            let tail = render_json_schema_to_typescript_inner(trailing, root, budget)?;
            parts.push(format!("...Array<{tail}>"));
        }
        format!("[{}]", parts.join(", "))
    } else if trailing == &JsonValue::Bool(false) && minimum > 0 {
        "never".to_string()
    } else if map.contains_key("items") {
        format!(
            "Array<{}>",
            render_json_schema_to_typescript_inner(trailing, root, budget)?
        )
    } else {
        "unknown[]".to_string()
    };
    let mut lengths = Vec::new();
    for keyword in ["minItems", "maxItems"] {
        if let Some(value) = map.get(keyword).and_then(JsonValue::as_u64) {
            lengths.push(format!("{keyword}: {value}"));
        }
    }
    Ok(if lengths.is_empty() {
        rendered
    } else {
        format!("{rendered} /* {} */", lengths.join("; "))
    })
}

fn has_property_description(value: &JsonValue) -> bool {
    value
        .get("description")
        .and_then(JsonValue::as_str)
        .is_some_and(|description| !description.is_empty())
}

fn property_comment_lines(description: &str) -> impl Iterator<Item = &str> {
    description
        .split(['\n', '\r', '\u{2028}', '\u{2029}'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
}

pub(super) fn render_json_schema_object(
    map: &serde_json::Map<String, JsonValue>,
    root: &JsonValue,
    budget: &mut RenderBudget,
    output: &mut PositionOutput,
) -> Rendered {
    let empty_properties = serde_json::Map::new();
    let properties = map
        .get("properties")
        .and_then(JsonValue::as_object)
        .unwrap_or(&empty_properties);
    let required_items = map.get("required").and_then(JsonValue::as_array);
    if properties
        .len()
        .saturating_add(required_items.map_or(0, Vec::len))
        > budget.nodes
    {
        return Err(());
    }
    let required = map
        .get("required")
        .and_then(JsonValue::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(JsonValue::as_str)
                .collect::<HashSet<_>>()
        })
        .unwrap_or_default();
    let additional = map
        .get("additionalProperties")
        .unwrap_or(&JsonValue::Bool(true));
    let has_patterns = map
        .get("patternProperties")
        .and_then(JsonValue::as_object)
        .is_some_and(|patterns| !patterns.is_empty());
    let mut names = properties
        .keys()
        .map(String::as_str)
        .chain(required.iter().copied())
        .collect::<Vec<_>>();
    names.sort_unstable();
    names.dedup();
    let multiline = properties.values().any(has_property_description);
    let mut lines = Vec::new();
    for name in &names {
        // patternProperties may constrain a required key even when it is absent
        // from properties. Do not declare that case impossible without matching it.
        let value = properties.get(*name).unwrap_or(if has_patterns {
            &JsonValue::Bool(true)
        } else {
            additional
        });
        if required.contains(name) && value == &JsonValue::Bool(false) {
            return Ok("never".to_string());
        }
        let description = value.get("description").and_then(JsonValue::as_str);
        let line_description = description.filter(|_| multiline);
        if let Some(description) = line_description {
            budget.spend(description.len())?;
        }
        budget.spend(name.len().saturating_mul(6))?;
        let property_name = render_json_schema_property_name(name);
        let property_type = render_schema_position(value, root, budget, false)?;
        // A reference can repeat the property's own guidance. Compare the
        // sanitized prefix in place; no copy is needed even for long descriptions.
        let property_type = description
            .and_then(|description| strip_description_prefix(&property_type, description))
            .unwrap_or(&property_type);
        let optional = if required.contains(name) { "" } else { "?" };
        lines.push((
            line_description,
            format!("{property_name}{optional}: {property_type};"),
        ));
    }
    if has_patterns {
        budget.incomplete = true;
        lines.push((
            None,
            "[key: string]: unknown; /* patternProperties not projected */".to_string(),
        ));
    } else if additional != &JsonValue::Bool(false) {
        let additional_type = render_json_schema_to_typescript_inner(additional, root, budget)?;
        if names.is_empty() || additional_type == "unknown" {
            lines.push((None, format!("[key: string]: {additional_type};")));
        } else {
            // TS index signatures also govern named fields. An unknown signature
            // is deliberately wider; the annotation preserves the extra-key rule.
            budget.incomplete = true;
            let annotation = sanitize_comment(&additional_type);
            lines.push((
                None,
                format!("[key: string]: unknown; /* additional keys: {annotation} */"),
            ));
        }
    }
    if lines.is_empty() {
        return Ok(EMPTY_OBJECT.to_string());
    }
    let closed = !has_patterns && additional == &JsonValue::Bool(false);
    // An intersection can widen the named shape; TypeScript cannot express
    // JSON Schema's branch-local closure. Retain the authoritative schema.
    budget.incomplete |= closed;
    let (open, separator, close) = match (multiline, closed) {
        (true, true) => ("{\n  ", "\n  ", "\n} /* additionalProperties: false */"),
        (false, true) => ("{ ", " ", " } /* additionalProperties: false */"),
        (true, false) => ("{\n  ", "\n  ", "\n}"),
        (false, false) => ("{ ", " ", " }"),
    };
    let parts = || {
        lines.iter().flat_map(|(description, line)| {
            (*description)
                .into_iter()
                .flat_map(property_comment_lines)
                .map(|comment| ("// ", comment))
                .chain(std::iter::once(("", line.as_str())))
        })
    };
    // Keep comments borrowed until the object cannot short-circuit to never.
    // The raw description charge above still governs traversal; this check
    // bounds the expanded lines and separators before allocating their output.
    let remaining = output
        .available_bytes
        .checked_sub(open.len() + close.len())
        .and_then(|remaining| {
            parts()
                .enumerate()
                .try_fold(remaining, |remaining, (index, (prefix, part))| {
                    let separator_bytes = if index == 0 { 0 } else { separator.len() };
                    remaining.checked_sub(separator_bytes + prefix.len() + part.len())
                })
        });
    let Some(remaining) = remaining else {
        // This object is included in the position's result. Defer its failure
        // until that boundary so later siblings still record their fragments.
        output.object_over_budget = true;
        return Ok(String::new());
    };
    let mut rendered = String::with_capacity(output.available_bytes - remaining);
    rendered.push_str(open);
    for (index, (prefix, part)) in parts().enumerate() {
        if index != 0 {
            rendered.push_str(separator);
        }
        rendered.push_str(prefix);
        rendered.push_str(part);
    }
    rendered.push_str(close);
    Ok(rendered)
}

fn render_json_schema_property_name(name: &str) -> String {
    if normalize_code_mode_identifier(name) == name {
        name.to_string()
    } else {
        JsonValue::String(name.to_string()).to_string()
    }
}
