use serde_json::Value as JsonValue;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use super::COMPOSITION_SCHEMA_KEYS;
use super::DEFINITION_TABLE_KEYS;
use super::DefinitionTraversal;
use super::SchemaResourceDialect;
use super::for_each_schema_child;
use super::traversal::NAMED_SCHEMA_TABLE_KEYS;
use super::traversal::SINGLE_SCHEMA_KEYS;

/// Address schema positions, not arbitrary data nested in literal values.
fn for_each_addressed_schema_child<'a>(
    map: &'a serde_json::Map<String, JsonValue>,
    path: &str,
    include_definitions: bool,
    visitor: &mut impl FnMut(&'a JsonValue, String, bool),
) {
    for table in NAMED_SCHEMA_TABLE_KEYS {
        let definition = table != "properties";
        if (!definition || include_definitions)
            && let Some(entries) = map.get(table).and_then(JsonValue::as_object)
        {
            for (name, schema) in entries {
                let name = name.replace('~', "~0").replace('/', "~1");
                visitor(schema, format!("{path}/{table}/{name}"), definition);
            }
        }
    }
    for key in SINGLE_SCHEMA_KEYS {
        if let Some(child) = map.get(key) {
            visitor(child, format!("{path}/{key}"), false);
        }
    }
    for key in COMPOSITION_SCHEMA_KEYS {
        if let Some(children) = map.get(key).and_then(JsonValue::as_array) {
            for (index, child) in children.iter().enumerate() {
                visitor(child, format!("{path}/{key}/{index}"), false);
            }
        }
    }
}

pub(crate) fn local_schema_pointer(reference: &str) -> Option<std::borrow::Cow<'_, str>> {
    let fragment = if reference.is_empty() {
        ""
    } else {
        reference.strip_prefix('#')?
    };
    let pointer = urlencoding::decode(fragment).ok()?;
    jsonptr::Pointer::parse(pointer.as_ref()).ok()?;
    Some(pointer)
}

pub(super) fn validate_local_schema_pointers(
    value: &JsonValue,
    resource: &JsonValue,
    path: &str,
    inherited: SchemaResourceDialect,
) -> Result<(), serde_json::Error> {
    let Some(map) = value.as_object() else {
        return Ok(());
    };
    let dialect = inherited.for_schema(map);
    let resource = if !dialect.ignores_id(map)
        && map
            .get(dialect.id_key())
            .and_then(JsonValue::as_str)
            .is_some_and(|id| !id.is_empty() && !id.starts_with('#'))
    {
        value
    } else {
        resource
    };
    if let Some(reference) = map.get("$ref").and_then(JsonValue::as_str)
        && (reference.is_empty() || reference.starts_with('#'))
    {
        let resolved = if let Some(pointer) = local_schema_pointer(reference) {
            resource.pointer(&pointer).is_some_and(|target| target.is_object() || target.is_boolean())
        } else {
            reference.strip_prefix('#')
                .and_then(|fragment| urlencoding::decode(fragment).ok())
                .is_some_and(|name| !name.is_empty() && !name.starts_with('/')
                    && resource_has_anchor(resource, name.as_ref(), dialect, true))
        };
        if !resolved {
            return Err(<serde_json::Error as serde::de::Error>::custom(format!(
                "unresolved local JSON Schema reference {reference:?} at #{path}/$ref"
            )));
        }
    }
    let mut result = Ok(());
    for_each_addressed_schema_child(map, path, true, &mut |child, path, _| {
        if result.is_ok() {
            result = validate_local_schema_pointers(child, resource, &path, dialect);
        }
    });
    result
}

fn resource_has_anchor(value: &JsonValue, target: &str, inherited: SchemaResourceDialect, root: bool) -> bool {
    let Some(map) = value.as_object() else {
        return false;
    };
    let dialect = inherited.for_schema(map);
    let id = (!dialect.ignores_id(map))
        .then(|| map.get(dialect.id_key()).and_then(JsonValue::as_str))
        .flatten();
    if !root && id.is_some_and(|id| !id.is_empty() && !id.starts_with('#')) {
        return false;
    }
    let matches = match dialect {
        SchemaResourceDialect::Current => map.get("$anchor").and_then(JsonValue::as_str) == Some(target),
        _ => id.and_then(|id| id.strip_prefix('#'))
            .and_then(|fragment| urlencoding::decode(fragment).ok())
            .is_some_and(|name| name == target),
    };
    if matches {
        return true;
    }
    let mut found = false;
    for_each_schema_child(map, DefinitionTraversal::Include, &mut |child| {
        if !found {
            found = resource_has_anchor(child, target, dialect, false);
        }
    });
    found
}

/// Prune definition entries only when the callable's single-resource
/// reachability is proven. Resource/anchor/URI cases stay intact.
pub(super) fn prune_unreachable_definitions(value: &mut JsonValue) {
    let mut has_definitions = false;
    if !supports_definition_pruning(value, true, &mut has_definitions) || !has_definitions {
        return;
    }
    let mut positions = BTreeSet::new();
    let mut definitions = BTreeMap::new();
    index_schema_positions(value, String::new(), false, &mut positions, &mut definitions);

    let mut reachable = BTreeSet::new();
    let mut pending = Vec::new();
    collect_local_targets(value, &mut pending);
    while let Some(target) = pending.pop() {
        // A pointer to an unmodeled schema position (or a whole map of defs)
        // is not evidence that any of its contents can be removed.
        if !positions.contains(target.as_str()) {
            return;
        }
        let ancestors = target.match_indices('/').skip(1).map(|(end, _)| &target[..end]);
        for path in ancestors.chain(std::iter::once(target.as_str())) {
            if let Some(&definition) = definitions.get(path)
                && reachable.insert(path.to_string())
            {
                collect_local_targets(definition, &mut pending);
            }
        }
    }
    remove_unreachable_definitions(value, "", &reachable);
}

fn supports_definition_pruning(value: &JsonValue, root: bool, has_definitions: &mut bool) -> bool {
    match value {
        JsonValue::Array(children) => children
            .iter()
            .all(|child| supports_definition_pruning(child, false, has_definitions)),
        JsonValue::Object(map) => {
            if (!root && (map.contains_key("$id") || map.contains_key("id")))
                || ["$dynamicRef", "$recursiveRef", "$dynamicAnchor", "$recursiveAnchor"]
                    .into_iter()
                    .any(|key| map.contains_key(key))
                || map.get("$ref").is_some_and(|reference| {
                    reference.as_str().and_then(local_schema_pointer).is_none()
                })
            {
                return false;
            }
            *has_definitions |= DEFINITION_TABLE_KEYS.iter().any(|key| map.contains_key(*key));
            let mut supported = true;
            for_each_schema_child(map, DefinitionTraversal::Include, &mut |child| {
                supported &= supports_definition_pruning(child, false, has_definitions);
            });
            supported
        }
        _ => true,
    }
}

fn index_schema_positions<'a>(
    value: &'a JsonValue,
    path: String,
    definition: bool,
    positions: &mut BTreeSet<String>,
    definitions: &mut BTreeMap<String, &'a JsonValue>,
) {
    if let Some(map) = value.as_object() {
        for_each_addressed_schema_child(map, &path, true, &mut |child, path, definition| {
            index_schema_positions(child, path, definition, positions, definitions);
        });
    }
    if definition {
        definitions.insert(path.clone(), value);
    }
    positions.insert(path);
}

fn collect_local_targets(value: &JsonValue, targets: &mut Vec<String>) {
    if let Some(map) = value.as_object() {
        if let Some(pointer) = map
            .get("$ref")
            .and_then(JsonValue::as_str)
            .and_then(local_schema_pointer)
        {
            targets.push(pointer.into_owned());
        }
        for_each_schema_child(map, DefinitionTraversal::Skip, &mut |child| {
            collect_local_targets(child, targets);
        });
    } else if let Some(children) = value.as_array() {
        for child in children {
            collect_local_targets(child, targets);
        }
    }
}

fn remove_unreachable_definitions(value: &mut JsonValue, path: &str, reachable: &BTreeSet<String>) {
    let Some(map) = value.as_object_mut() else {
        return;
    };
    for table in NAMED_SCHEMA_TABLE_KEYS {
        let definition = table != "properties";
        if let Some(entries) = map.get_mut(table).and_then(JsonValue::as_object_mut) {
            entries.retain(|name, schema| {
                let name = name.replace('~', "~0").replace('/', "~1");
                let path = format!("{path}/{table}/{name}");
                if definition && !reachable.contains(&path) {
                    return false;
                }
                remove_unreachable_definitions(schema, &path, reachable);
                true
            });
            if definition && entries.is_empty() {
                map.remove(table);
            }
        }
    }
    for key in SINGLE_SCHEMA_KEYS {
        if let Some(child) = map.get_mut(key) {
            remove_unreachable_definitions(child, &format!("{path}/{key}"), reachable);
        }
    }
    for key in COMPOSITION_SCHEMA_KEYS {
        if let Some(children) = map.get_mut(key).and_then(JsonValue::as_array_mut) {
            for (index, child) in children.iter_mut().enumerate() {
                remove_unreachable_definitions(child, &format!("{path}/{key}/{index}"), reachable);
            }
        }
    }
}
