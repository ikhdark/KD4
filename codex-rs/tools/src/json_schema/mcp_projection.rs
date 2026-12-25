use serde_json::Value as JsonValue;
use serde_json::json;
use std::collections::BTreeSet;

use super::CARDINALITY_KEYS;
use super::COMPOSITION_SCHEMA_KEYS;
use super::DEFINITION_TABLE_KEYS;
use super::DefinitionTraversal;
use super::JsonSchema;
use super::SchemaResourceDialect;
use super::UNSUPPORTED_ASSERTION_KEYS;
use super::exact_u64_cardinality;
use super::for_each_schema_child;
use super::parse_owned_tool_input_schema;
use super::parse_tool_input_schema;
use super::traversal::NAMED_SCHEMA_TABLE_KEYS;
use super::traversal::SINGLE_SCHEMA_KEYS;

/// MCP presentation may be a permissive approximation: its runtime validates
/// the original provider schema before dispatch. Other tool owners stay strict.
pub(crate) fn parse_mcp_input_schema(input: &JsonValue) -> Result<(JsonSchema, bool), serde_json::Error> {
    if let Ok(schema) = parse_tool_input_schema(input) {
        return Ok((schema, false));
    }
    // Root definition entries keep their identity through projection. Refs to
    // relocated applicators, external resources or nested resource scopes do not.
    let definitions = mcp_projection_has_single_resource(input, true).then(|| {
        DEFINITION_TABLE_KEYS
            .into_iter()
            .flat_map(|table| {
                input.get(table).and_then(JsonValue::as_object).into_iter()
                    .flat_map(move |entries| {
                        entries.keys().map(move |name| DefinitionPointer {
                            table,
                            name: name.clone(),
                        })
                    })
            })
            .collect::<BTreeSet<_>>()
    });
    let mut projected = input.clone();
    project_mcp_schema(
        &mut projected,
        definitions.as_ref(),
        SchemaResourceDialect::Current,
    );
    parse_owned_tool_input_schema(projected).map(|schema| (schema, true))
}

fn mcp_projection_has_single_resource(value: &JsonValue, root: bool) -> bool {
    match value {
        JsonValue::Array(values) => values
            .iter()
            .all(|value| mcp_projection_has_single_resource(value, false)),
        JsonValue::Object(map) => {
            let mut single = (root || !map.contains_key("$id")) && !map.contains_key("id");
            for_each_schema_child(map, DefinitionTraversal::Include, &mut |child| {
                single &= mcp_projection_has_single_resource(child, false);
            });
            single
        }
        _ => true,
    }
}

fn project_mcp_schema(
    value: &mut JsonValue,
    definitions: Option<&BTreeSet<DefinitionPointer>>,
    inherited: SchemaResourceDialect,
) {
    if let Some(reference) = value.get("$ref") {
        let stable = definitions.is_some_and(|definitions| {
            reference.as_str().is_some_and(|reference| {
                reference == "#"
                    || (reference.strip_prefix('#')
                        .and_then(|fragment| urlencoding::decode(fragment).ok())
                        .is_some_and(|pointer| pointer.split('/').count() == 3)
                        && parse_local_definition_ref(reference)
                            .is_some_and(|pointer| definitions.contains(&pointer)))
            })
        });
        // Widen an unproven reference node including draft-07 ignored siblings,
        // never publishing dangling refs or accidentally imposing its siblings.
        if !stable {
            *value = json!({});
            return;
        }
    }
    if value == &JsonValue::Bool(false) {
        *value = json!({});
    }
    let Some(map) = value.as_object_mut() else {
        return;
    };
    let dialect = inherited.for_schema(map);
    if matches!(dialect, SchemaResourceDialect::Draft04) {
        // Draft 04 uses boolean exclusivity flags. The provider subset has
        // numeric exclusive bounds, so retain the inclusive bound as a safe
        // widening and let the authoritative Draft 04 validator enforce it.
        for key in ["exclusiveMinimum", "exclusiveMaximum"] {
            if map.get(key).is_some_and(JsonValue::is_boolean) {
                map.remove(key);
            }
        }
    }
    // Valid cardinalities may be larger than the provider representation.
    // A dropped maximum or minimum only widens the presentation.
    for key in CARDINALITY_KEYS {
        if let Some(number) = map.get(key).and_then(JsonValue::as_number)
            && exact_u64_cardinality(number).is_none()
        {
            map.remove(key);
        }
    }
    if map.contains_key("patternProperties") {
        // Keys accepted by a removed pattern must not become forbidden extras.
        map.remove("additionalProperties");
    }
    if map
        .get("prefixItems")
        .and_then(JsonValue::as_array)
        .is_some_and(|items| !items.is_empty())
    {
        // `items` constrains only the tail in 2020-12, not the tuple prefix.
        map.insert("items".into(), json!({}));
    }
    for key in UNSUPPORTED_ASSERTION_KEYS {
        map.remove(*key);
    }
    // Widening branches can make a valid oneOf match several branches. Use
    // anyOf for presentation, including branches reached through local refs.
    if let Some(branches) = map.remove("oneOf") {
        if map.contains_key("anyOf") {
            if let JsonValue::Array(all) = map.entry("allOf").or_insert_with(|| json!([])) {
                all.push(json!({"anyOf": branches}));
            }
        } else {
            map.insert("anyOf".into(), branches);
        }
    }
    for key in NAMED_SCHEMA_TABLE_KEYS {
        if let Some(JsonValue::Object(children)) = map.get_mut(key) {
            for child in children.values_mut() {
                project_mcp_schema(child, definitions, dialect);
            }
        }
    }
    if map.get("items").is_some_and(JsonValue::is_array) {
        map.insert("items".into(), json!({}));
    }
    for key in SINGLE_SCHEMA_KEYS {
        if let Some(child) = map.get_mut(key) {
            // additionalProperties:false is representable and must stay closed.
            if key != "additionalProperties" || !child.is_boolean() {
                project_mcp_schema(child, definitions, dialect);
            }
        }
    }
    for key in COMPOSITION_SCHEMA_KEYS {
        if let Some(JsonValue::Array(children)) = map.get_mut(key) {
            for child in children {
                project_mcp_schema(child, definitions, dialect);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct DefinitionPointer {
    table: &'static str,
    name: String,
}

fn parse_local_definition_ref(schema_ref: &str) -> Option<DefinitionPointer> {
    let fragment = schema_ref.strip_prefix('#')?;
    let pointer = urlencoding::decode(fragment).ok()?;
    let pointer = jsonptr::Pointer::parse(pointer.as_ref()).ok()?;

    let (table_token, pointer) = pointer.split_front()?;
    let table = table_token.decoded();
    let table = DEFINITION_TABLE_KEYS
        .into_iter()
        .find(|candidate| table.as_ref() == *candidate)?;

    // Responses API non-strict mode accepts nested local refs such as
    // `#/$defs/User/properties/name`, so keep the parent definition reachable.
    let (name, _) = pointer.split_front()?;
    Some(DefinitionPointer {
        table,
        name: name.decoded().into_owned(),
    })
}
