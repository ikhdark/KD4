//! Mixed-namespace and flat-v2 schema bundles and their reference closure.

use super::GeneratedSchema;
use super::json_schema::IGNORED_DEFINITIONS;
use super::json_schema::annotate_schema;
use super::json_schema::remove_schema_titles;
use anyhow::Result;
use anyhow::anyhow;
use serde_json::Map;
use serde_json::Value;
use std::collections::HashMap;
use std::collections::HashSet;

const SPECIAL_DEFINITIONS: &[&str] = &[
    "ClientNotification",
    "ClientRequest",
    "ServerNotification",
    "ServerRequest",
];
const FLAT_V2_SHARED_DEFINITIONS: &[&str] =
    &["ClientRequest", "OverloadErrorData", "ServerNotification"];

pub(super) fn build_schema_bundle(schemas: Vec<GeneratedSchema>) -> Result<Value> {
    let namespaced_types = collect_namespaced_types(&schemas);
    let shared_roots: HashSet<_> = schemas
        .iter()
        .filter(|schema| SPECIAL_DEFINITIONS.contains(&schema.logical_name()))
        .map(|schema| schema.logical_name().to_owned())
        .collect();
    let mut definitions = Map::new();

    for schema in schemas {
        let GeneratedSchema {
            namespace,
            logical_name,
            mut value,
            in_v1_dir,
        } = schema;

        if IGNORED_DEFINITIONS.contains(&logical_name.as_str()) {
            continue;
        }

        let namespace_for_local = |name: &str| {
            if in_v1_dir || SPECIAL_DEFINITIONS.contains(&name) {
                None
            } else {
                namespace
                    .as_deref()
                    .or_else(|| namespaced_types.get(name).map(String::as_str))
            }
        };
        let legacy_definitions = take_definition_map(&mut value, "definitions", &logical_name)?;
        let modern_definitions = take_definition_map(&mut value, "$defs", &logical_name)?;
        // Only legacy v1 definitions override the normal namespace assignment.
        // $defs is a separate source container and must own a key before it moves.
        let v1_names: HashSet<_> = if in_v1_dir {
            legacy_definitions.keys().cloned().collect()
        } else {
            HashSet::new()
        };
        let modern_names: HashSet<_> = modern_definitions.keys().cloned().collect();
        let retarget = |reference: &str| {
            let namespace_for_reference = |name: &str| {
                if in_v1_dir
                    && !reference.starts_with("#/$defs/")
                    && !SPECIAL_DEFINITIONS.contains(&name)
                {
                    namespaced_types.get(name).map(String::as_str)
                } else {
                    namespace_for_local(name)
                }
            };
            retarget_local_ref(reference, &namespace_for_reference, &v1_names, &modern_names)
        };

        rewrite_refs(&mut value, &retarget);
        for defs in [legacy_definitions, modern_definitions] {
            for (name, mut definition) in defs {
                if IGNORED_DEFINITIONS.contains(&name.as_str()) || shared_roots.contains(&name) {
                    // A registered shared envelope is authoritative, even when
                    // the embedded generator copy has legacy envelope variants.
                    continue;
                }
                annotate_schema(&mut definition, Some(name.as_str()));
                rewrite_refs(&mut definition, &retarget);
                if let Some(ns) = namespace_for_local(&name) {
                    insert_into_namespace(&mut definitions, ns, name, definition, false)?;
                } else {
                    insert_definition(&mut definitions, name, definition, "root", true)?;
                }
            }
        }

        if let Some(ns) = namespace
            .as_deref()
            .filter(|_| !SPECIAL_DEFINITIONS.contains(&logical_name.as_str()))
        {
            insert_into_namespace(&mut definitions, ns, logical_name, value, true)?;
        } else {
            insert_definition(&mut definitions, logical_name, value, "root", true)?;
        }
    }

    let mut root = Map::new();
    root.insert(
        "$schema".to_string(),
        Value::String("http://json-schema.org/draft-07/schema#".into()),
    );
    root.insert(
        "title".to_string(),
        Value::String("CodexAppServerProtocol".into()),
    );
    root.insert("type".to_string(), Value::String("object".into()));
    root.insert("definitions".to_string(), Value::Object(definitions));

    Ok(Value::Object(root))
}

/// Build a datamodel-code-generator-friendly v2 bundle from the mixed export.
///
/// The full bundle keeps v2 schemas nested under `definitions.v2`, plus a few
/// shared root definitions like `ClientRequest` and `ServerNotification`.
/// Python codegen only walks one definitions map level, so
/// a direct feed would treat `v2` itself as a schema and miss unreferenced v2
/// leaves. This helper flattens all v2 definitions to the root definitions map,
/// then pulls in the shared root schemas and any non-v2 transitive deps they
/// still reference. Keep the shared root unions intact here: some valid
/// request/notification/event variants are inline or only reference shared root
/// helpers, so filtering them by the presence of a `#/definitions/v2/` ref
/// would silently drop real API surface from the flat bundle.
pub(super) fn build_flat_v2_schema(bundle: &Value) -> Result<Value> {
    let Value::Object(root) = bundle else {
        return Err(anyhow!("expected bundle root to be an object"));
    };
    let definitions = root
        .get("definitions")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("expected bundle definitions map"))?;
    let v2_definitions = definitions
        .get("v2")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("expected v2 namespace in bundle definitions"))?;

    let title = root
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("CodexAppServerProtocol");
    let mut flat_bundle = Value::Object(
        root.iter()
            .filter(|(key, _)| key.as_str() != "definitions")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    );
    let mut non_v2_refs = collect_non_v2_refs(&flat_bundle);
    for schema in v2_definitions.values() {
        collect_non_v2_refs_inner(schema, &mut non_v2_refs);
    }
    non_v2_refs.extend(
        FLAT_V2_SHARED_DEFINITIONS.iter().map(|name| (*name).to_owned()),
    );

    let flatten_ref = |reference: &str| {
        reference
            .strip_prefix("#/definitions/v2/")
            .map(|suffix| format!("#/definitions/{suffix}"))
    };
    rewrite_refs(&mut flat_bundle, &flatten_ref);
    let mut flat_definitions = v2_definitions.clone();
    for schema in flat_definitions.values_mut() {
        rewrite_refs(schema, &flatten_ref);
    }
    for name in collect_definition_dependencies(definitions, non_v2_refs) {
        if name == "v2" {
            continue;
        }
        if let Some(schema) = definitions.get(&name) {
            let mut schema = schema.clone();
            rewrite_refs(&mut schema, &flatten_ref);
            insert_definition(&mut flat_definitions, name, schema, "flat v2", false)?;
        }
    }

    flat_bundle["title"] = Value::String(format!("{title}V2"));
    flat_bundle["definitions"] = Value::Object(flat_definitions);
    ensure_referenced_definitions_present(&flat_bundle, "flat v2", true)?;
    Ok(flat_bundle)
}

fn collect_non_v2_refs(value: &Value) -> HashSet<String> {
    let mut refs = HashSet::new();
    collect_non_v2_refs_inner(value, &mut refs);
    refs
}

fn collect_non_v2_refs_inner(value: &Value, refs: &mut HashSet<String>) {
    if let Some(reference) = value.get("$ref").and_then(Value::as_str)
        && !reference.starts_with("#/definitions/v2/")
        && let Some(name) = super::json_schema::local_definition_name(reference, "definitions")
    {
        refs.insert(name.into_owned());
    }
    super::json_schema::for_each_schema_child(value, true, &mut |child| collect_non_v2_refs_inner(child, refs));
}

fn collect_definition_dependencies(
    definitions: &Map<String, Value>,
    names: HashSet<String>,
) -> HashSet<String> {
    let mut seen = HashSet::new();
    let mut to_process: Vec<String> = names.into_iter().collect();
    while let Some(name) = to_process.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let Some(schema) = definitions.get(&name) else {
            continue;
        };
        for dep in collect_non_v2_refs(schema) {
            if !seen.contains(&dep) {
                to_process.push(dep);
            }
        }
    }
    seen
}

fn rewrite_refs(value: &mut Value, rewrite: &impl Fn(&str) -> Option<String>) {
    if let Some(reference) = value.get_mut("$ref")
        && let Some(replacement) = reference.as_str().and_then(rewrite)
    {
        *reference = Value::String(replacement);
    }
    super::json_schema::for_each_schema_child_mut(value, true, &mut |child| {
        rewrite_refs(child, rewrite);
    });
}

pub(super) fn ensure_referenced_definitions_present(
    schema: &Value,
    label: &str,
    flat: bool,
) -> Result<()> {
    let _definitions = schema
        .get("definitions")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("expected definitions map in {label} schema"))?;
    let mut missing = HashSet::new();
    collect_missing_definitions(schema, schema, flat, &mut missing);
    if missing.is_empty() {
        return Ok(());
    }
    let mut missing_names: Vec<_> = missing.into_iter().collect();
    missing_names.sort();
    Err(anyhow!(
        "{label} schema has unresolved definition references: {}",
        missing_names.join(", ")
    ))
}

fn collect_missing_definitions(
    value: &Value,
    root: &Value,
    flat: bool,
    missing: &mut HashSet<String>,
) {
    if let Some(reference) = value.get("$ref").and_then(Value::as_str)
        && (reference.starts_with("#/definitions/") || reference.starts_with("#/$defs/"))
        && ((flat && reference.starts_with("#/definitions/v2/"))
            || root.pointer(&reference[1..]).is_none())
    {
        missing.insert(reference.to_owned());
    }
    super::json_schema::for_each_schema_child(value, true, &mut |child| {
        collect_missing_definitions(child, root, flat, missing);
    });
}

fn insert_into_namespace(
    definitions: &mut Map<String, Value>,
    namespace: &str,
    name: String,
    schema: Value,
    prefer_standalone: bool,
) -> Result<()> {
    let entry = definitions
        .entry(namespace.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    match entry {
        Value::Object(map) => {
            insert_definition(map, name, schema, &format!("namespace `{namespace}`"), prefer_standalone)
        }
        _ => Err(anyhow!("expected namespace {namespace} to be an object")),
    }
}

fn insert_definition(
    definitions: &mut Map<String, Value>,
    name: String,
    schema: Value,
    location: &str,
    replace_equivalent: bool,
) -> Result<()> {
    if let Some(existing) = definitions.get_mut(&name) {
        if existing == &schema {
            return Ok(());
        }

        // Schemars includes the dialect and type title on standalone roots but
        // omits them on the same type embedded in another schema's definitions.
        // Generated branch titles also depend on standalone/embedded context.
        // Compare validation, preserving dialects and opaque instance data.
        let normalize = |value: &Value| {
            let mut value = value.clone();
            remove_schema_titles(&mut value);
            if let Some(map) = value.as_object_mut() {
                if map.get("$schema").and_then(Value::as_str)
                    == Some("http://json-schema.org/draft-07/schema#")
                {
                    map.remove("$schema");
                }
            }
            value
        };
        if normalize(existing) == normalize(&schema) {
            // Prefer a registered standalone owner's presentation over inferred
            // embedded annotations, without admitting incompatible validation.
            if replace_equivalent {
                *existing = schema;
            }
            return Ok(());
        }

        let existing_title = existing
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("<untitled>");
        let new_title = schema
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("<untitled>");
        return Err(anyhow!(
            "schema definition collision in {location}: {name} (existing title: {existing_title}, new title: {new_title}); use #[schemars(rename = \"...\")] to rename one of the conflicting schema definitions"
        ));
    }

    definitions.insert(name, schema);
    Ok(())
}

fn take_definition_map(
    schema: &mut Value,
    key: &str,
    schema_name: &str,
) -> Result<Map<String, Value>> {
    match schema.as_object_mut().and_then(|object| object.remove(key)) {
        Some(Value::Object(definitions)) => Ok(definitions),
        None => Ok(Map::new()),
        Some(_) => Err(anyhow!(
            "expected an object at {key} in schema {schema_name}"
        )),
    }
}

fn retarget_local_ref<'a>(
    reference: &str,
    namespace_for_definition: &impl Fn(&str) -> Option<&'a str>,
    v1_names: &HashSet<String>,
    modern_names: &HashSet<String>,
) -> Option<String> {
    if let Some(suffix) = reference.strip_prefix("#/$defs/") {
        let name = super::json_schema::local_definition_name(reference, "$defs")?;
        if !modern_names.contains(name.as_ref()) {
            return None;
        }
        return Some(match namespace_for_definition(&name) {
            Some(ns) => format!("#/definitions/{ns}/{suffix}"),
            None => format!("#/definitions/{suffix}"),
        });
    }
    let suffix = reference.strip_prefix("#/definitions/")?;
    let name = super::json_schema::local_definition_name(reference, "definitions")?;
    if v1_names.contains(name.as_ref()) || suffix.starts_with("v2/") {
        return None;
    }
    namespace_for_definition(&name)
        .filter(|ns| {
            !suffix
                .strip_prefix(*ns)
                .is_some_and(|tail| tail.starts_with('/'))
        })
        .map(|ns| format!("#/definitions/{ns}/{suffix}"))
}

fn collect_namespaced_types(schemas: &[GeneratedSchema]) -> HashMap<String, String> {
    let mut types = HashMap::new();
    for schema in schemas {
        if let Some(ns) = schema.namespace() {
            for name in std::iter::once(schema.logical_name()).chain(
                ["definitions", "$defs"]
                    .iter()
                    .filter_map(|key| schema.value().get(*key).and_then(Value::as_object))
                    .flat_map(|definitions| definitions.keys().map(String::as_str)),
            ) {
                if !SPECIAL_DEFINITIONS.contains(&name) {
                    types.entry(name.to_owned()).or_insert_with(|| ns.to_owned());
                }
            }
        }
    }
    types
}

