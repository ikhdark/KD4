use serde::Deserialize;
use serde::Serialize;
use serde_json::Number;
use serde_json::Value as JsonValue;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

const DEFINITION_TABLE_KEYS: [&str; 2] = ["$defs", "definitions"];
const SCHEMA_CHILD_KEYS: [&str; 4] = ["items", "anyOf", "oneOf", "allOf"];
const COMPOSITION_SCHEMA_KEYS: [&str; 3] = ["anyOf", "oneOf", "allOf"];
const UNSUPPORTED_ASSERTION_KEYS: &[&str] = &[
    "not",
    "if",
    "then",
    "else",
    "prefixItems",
    "additionalItems",
    "contains",
    "minContains",
    "maxContains",
    "uniqueItems",
    "minProperties",
    "maxProperties",
    "patternProperties",
    "propertyNames",
    "dependencies",
    "dependentRequired",
    "dependentSchemas",
    "unevaluatedItems",
    "unevaluatedProperties",
    "$dynamicRef",
    "$recursiveRef",
    "$dynamicAnchor",
    "$recursiveAnchor",
];

/// Primitive JSON Schema type names we support in tool definitions.
///
/// This mirrors the OpenAI Structured Outputs subset for JSON Schema `type`:
/// string, number, boolean, integer, object, array, and null.
/// Keywords such as `enum`, `const`, `anyOf`, `oneOf`, and `allOf` are modeled
/// separately.
/// See <https://developers.openai.com/api/docs/guides/structured-outputs#supported-schemas>.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum JsonSchemaPrimitiveType {
    String,
    Number,
    Boolean,
    Integer,
    Object,
    Array,
    Null,
}

/// JSON Schema `type` supports either a single type name or a union of names.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum JsonSchemaType {
    Single(JsonSchemaPrimitiveType),
    Multiple(Vec<JsonSchemaPrimitiveType>),
}

/// Generic JSON-Schema subset needed for our tool definitions.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct JsonSchema {
    #[serde(rename = "$schema", skip_serializing_if = "Option::is_none")]
    pub schema_dialect: Option<String>,
    #[serde(rename = "$id", skip_serializing_if = "Option::is_none")]
    pub schema_id: Option<String>,
    #[serde(rename = "id", skip_serializing_if = "Option::is_none")]
    pub legacy_schema_id: Option<String>,
    #[serde(rename = "$anchor", skip_serializing_if = "Option::is_none")]
    pub schema_anchor: Option<String>,
    #[serde(rename = "$ref", skip_serializing_if = "Option::is_none")]
    pub schema_ref: Option<String>,
    #[serde(
        rename = "type",
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_schema_type"
    )]
    pub schema_type: Option<JsonSchemaType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// Annotation only; the harness does not apply defaults to omitted arguments.
    #[serde(
        default,
        deserialize_with = "deserialize_default_annotation",
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_canonical_literal"
    )]
    pub default: Option<JsonValue>,
    /// Responses-only marker for reviewed encrypted tool parameters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encrypted: Option<bool>,
    #[serde(
        rename = "enum",
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_canonical_literal"
    )]
    pub enum_values: Option<Vec<JsonValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    #[serde(rename = "minLength", skip_serializing_if = "Option::is_none")]
    pub min_length: Option<u64>,
    #[serde(rename = "maxLength", skip_serializing_if = "Option::is_none")]
    pub max_length: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum: Option<Number>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maximum: Option<Number>,
    #[serde(rename = "exclusiveMinimum", skip_serializing_if = "Option::is_none")]
    pub exclusive_minimum: Option<Number>,
    #[serde(rename = "exclusiveMaximum", skip_serializing_if = "Option::is_none")]
    pub exclusive_maximum: Option<Number>,
    #[serde(rename = "multipleOf", skip_serializing_if = "Option::is_none")]
    pub multiple_of: Option<Number>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<Box<JsonSchema>>,
    #[serde(rename = "minItems", skip_serializing_if = "Option::is_none")]
    pub min_items: Option<u64>,
    #[serde(rename = "maxItems", skip_serializing_if = "Option::is_none")]
    pub max_items: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub properties: Option<BTreeMap<String, JsonSchema>>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_required"
    )]
    pub required: Option<Vec<String>>,
    #[serde(
        rename = "additionalProperties",
        skip_serializing_if = "Option::is_none"
    )]
    pub additional_properties: Option<AdditionalProperties>,
    #[serde(rename = "anyOf", skip_serializing_if = "Option::is_none")]
    pub any_of: Option<Vec<JsonSchema>>,
    #[serde(rename = "oneOf", skip_serializing_if = "Option::is_none")]
    pub one_of: Option<Vec<JsonSchema>>,
    #[serde(rename = "allOf", skip_serializing_if = "Option::is_none")]
    pub all_of: Option<Vec<JsonSchema>>,
    #[serde(rename = "$defs", skip_serializing_if = "Option::is_none")]
    pub defs: Option<BTreeMap<String, JsonSchema>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub definitions: Option<BTreeMap<String, JsonSchema>>,
}

fn deserialize_default_annotation<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<JsonValue>, D::Error> {
    JsonValue::deserialize(deserializer).map(Some)
}

pub(crate) fn canonical_json(mut value: JsonValue) -> JsonValue {
    value.sort_all_objects();
    value
}

fn serialize_canonical_literal<T: Serialize, S: serde::Serializer>(
    value: &T,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    canonical_json(serde_json::to_value(value).map_err(serde::ser::Error::custom)?)
        .serialize(serializer)
}

fn serialize_required<S: serde::Serializer>(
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

fn serialize_schema_type<S: serde::Serializer>(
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

impl JsonSchema {
    /// Construct a scalar/object/array schema with a single JSON Schema type.
    fn typed(schema_type: JsonSchemaPrimitiveType, description: Option<String>) -> Self {
        Self {
            schema_type: Some(JsonSchemaType::Single(schema_type)),
            description,
            ..Default::default()
        }
    }

    pub fn any_of(variants: Vec<JsonSchema>, description: Option<String>) -> Self {
        Self {
            description,
            any_of: Some(variants),
            ..Default::default()
        }
    }

    /// Accept explicit JSON null as well as the original schema. The enclosing
    /// object's required set still controls whether omission is allowed.
    pub fn allow_null(mut self) -> Self {
        // Plain typed shapes keep properties/items at the original schema
        // path, including focused Code Mode selector contracts.
        if self.enum_values.is_none()
            && self.any_of.is_none()
            && self.one_of.is_none()
            && self.all_of.is_none()
            && !self.contains_reference()
            && let Some(JsonSchemaType::Single(kind)) = self.schema_type.as_ref()
        {
            let kind = *kind;
            if kind != JsonSchemaPrimitiveType::Null {
                self.schema_type = Some(JsonSchemaType::Multiple(vec![
                    kind,
                    JsonSchemaPrimitiveType::Null,
                ]));
            }
            return self;
        }
        let description = self.description.take();
        let schema_dialect = self.schema_dialect.take();
        // The original branch, not the nullable wrapper, remains the target
        // of recursive references. Explicit resource IDs stay with their schema.
        let dialect = SchemaResourceDialect::Current.for_uri(schema_dialect.as_deref());
        self.relocate_local_references(dialect);
        Self {
            schema_dialect,
            ..Self::any_of(vec![self, Self::null(None)], description)
        }
    }

    fn contains_reference(&self) -> bool {
        self.schema_ref.is_some() || self.children().any(Self::contains_reference)
    }

    fn children(&self) -> impl Iterator<Item = &Self> {
        [
            self.properties.as_ref(),
            self.defs.as_ref(),
            self.definitions.as_ref(),
        ]
        .into_iter()
        .flatten()
        .flat_map(|entries| entries.values())
        .chain(self.items.as_deref())
        .chain(self.additional_properties.iter().filter_map(|additional| {
            match additional {
                AdditionalProperties::Schema(schema) => Some(schema.as_ref()),
                AdditionalProperties::Boolean(_) => None,
            }
        }))
        .chain(
            [self.any_of.as_ref(), self.one_of.as_ref(), self.all_of.as_ref()]
                .into_iter()
                .flatten()
                .flatten(),
        )
    }

    fn relocate_local_references(&mut self, inherited: SchemaResourceDialect) {
        let dialect = inherited.for_uri(self.schema_dialect.as_deref());
        if !(dialect.ignores_ref_siblings() && self.schema_ref.is_some())
            && self
                .schema_id
                .as_deref()
                .is_some_and(|id| !id.is_empty() && !id.starts_with('#'))
        {
            return;
        }
        if let Some(reference) = &mut self.schema_ref
            && local_schema_pointer(reference).is_some()
        {
            let fragment = reference.strip_prefix('#').unwrap_or(reference);
            *reference = format!("#/anyOf/0{fragment}");
        }
        for child in [&mut self.properties, &mut self.defs, &mut self.definitions]
            .into_iter()
            .flatten()
            .flat_map(|entries| entries.values_mut())
        {
            child.relocate_local_references(dialect);
        }
        if let Some(child) = &mut self.items {
            child.relocate_local_references(dialect);
        }
        if let Some(AdditionalProperties::Schema(child)) = &mut self.additional_properties {
            child.relocate_local_references(dialect);
        }
        for child in [&mut self.any_of, &mut self.one_of, &mut self.all_of]
            .into_iter()
            .flatten()
            .flatten()
        {
            child.relocate_local_references(dialect);
        }
    }

    pub fn one_of(variants: Vec<JsonSchema>, description: Option<String>) -> Self {
        Self {
            description,
            one_of: Some(variants),
            ..Default::default()
        }
    }

    pub fn all_of(variants: Vec<JsonSchema>, description: Option<String>) -> Self {
        Self {
            description,
            all_of: Some(variants),
            ..Default::default()
        }
    }

    pub fn boolean(description: Option<String>) -> Self {
        Self::typed(JsonSchemaPrimitiveType::Boolean, description)
    }

    pub fn string(description: Option<String>) -> Self {
        Self::typed(JsonSchemaPrimitiveType::String, description)
    }

    pub fn with_encrypted(mut self) -> Self {
        self.encrypted = Some(true);
        self
    }

    pub fn number(description: Option<String>) -> Self {
        Self::typed(JsonSchemaPrimitiveType::Number, description)
    }

    pub fn integer(description: Option<String>) -> Self {
        Self::typed(JsonSchemaPrimitiveType::Integer, description)
    }

    pub fn null(description: Option<String>) -> Self {
        Self::typed(JsonSchemaPrimitiveType::Null, description)
    }

    pub fn string_enum(values: Vec<JsonValue>, description: Option<String>) -> Self {
        Self {
            schema_type: Some(JsonSchemaType::Single(JsonSchemaPrimitiveType::String)),
            description,
            enum_values: Some(values),
            ..Default::default()
        }
    }

    pub fn array(items: JsonSchema, description: Option<String>) -> Self {
        Self {
            schema_type: Some(JsonSchemaType::Single(JsonSchemaPrimitiveType::Array)),
            description,
            items: Some(Box::new(items)),
            ..Default::default()
        }
    }

    pub fn object(
        properties: BTreeMap<String, JsonSchema>,
        required: Option<Vec<String>>,
        additional_properties: Option<AdditionalProperties>,
    ) -> Self {
        Self {
            schema_type: Some(JsonSchemaType::Single(JsonSchemaPrimitiveType::Object)),
            properties: Some(properties),
            required,
            additional_properties,
            ..Default::default()
        }
    }
}

/// Whether additional properties are allowed, and if so, any required schema.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum AdditionalProperties {
    Boolean(bool),
    Schema(Box<JsonSchema>),
}

impl From<bool> for AdditionalProperties {
    fn from(value: bool) -> Self {
        Self::Boolean(value)
    }
}

impl From<JsonSchema> for AdditionalProperties {
    fn from(value: JsonSchema) -> Self {
        Self::Schema(Box::new(value))
    }
}

/// Parse the tool `input_schema` or return an error for invalid schema.
pub fn parse_tool_input_schema(input_schema: &JsonValue) -> Result<JsonSchema, serde_json::Error> {
    parse_owned_tool_input_schema(input_schema.clone())
}

pub(crate) fn parse_owned_tool_input_schema(
    input_schema: JsonValue,
) -> Result<JsonSchema, serde_json::Error> {
    // Descriptions carry restrictions validation cannot express. Bound their
    // presentation at discovery/output boundaries, never the stored contract.
    prepare_tool_input_schema(input_schema)
}

/// Compatibility entry point; all parsing preserves authoritative guidance.
pub fn parse_tool_input_schema_without_compaction(
    input_schema: &JsonValue,
) -> Result<JsonSchema, serde_json::Error> {
    parse_tool_input_schema(input_schema)
}

fn prepare_tool_input_schema(mut input_schema: JsonValue) -> Result<JsonSchema, serde_json::Error> {
    let mut features = SchemaFeatures::default();
    validate_schema_nodes(&input_schema, "#", &mut features)?;
    // Compatibility is limited to the callable argument envelope. Nested
    // applicators constrain their own instance types, not all JSON values.
    if let Some(map) = input_schema.as_object_mut()
        && !map.contains_key("type")
        && !map.contains_key("$ref")
        && !map.contains_key("enum")
        && !map.contains_key("const")
        && !has_composition_keyword(map)
        && ["properties", "required", "additionalProperties"]
            .iter()
            .any(|key| map.contains_key(*key))
    {
        map.insert("type".into(), json!("object"));
    }
    if features.definitions {
        prune_unreachable_definitions(&mut input_schema);
    }
    if features.references {
        // Validate authored locations before compatibility can add defaults.
        validate_local_schema_pointers(&input_schema, &input_schema, "", SchemaResourceDialect::Current)?;
    }
    sanitize_json_schema(&mut input_schema, SchemaResourceDialect::Current);
    reject_unsupported_assertions(&input_schema)?;
    let schema = deserialize_tool_input_schema(input_schema)?;
    if features.references {
        // Lowering and typed conversion can both remove target locations.
        let retained = serde_json::to_value(&schema)?;
        validate_local_schema_pointers(&retained, &retained, "", SchemaResourceDialect::Current)?;
    }
    Ok(schema)
}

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
    for key in ["properties", "$defs", "definitions"] {
        if let Some(JsonValue::Object(children)) = map.get_mut(key) {
            for child in children.values_mut() {
                project_mcp_schema(child, definitions, dialect);
            }
        }
    }
    if map.get("items").is_some_and(JsonValue::is_array) {
        map.insert("items".into(), json!({}));
    }
    for key in ["items", "additionalProperties"] {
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

#[derive(Default)]
struct SchemaFeatures {
    definitions: bool,
    references: bool,
}

fn validate_schema_nodes(value: &JsonValue, path: &str, features: &mut SchemaFeatures) -> Result<(), serde_json::Error> {
    if let JsonValue::Array(values) = value {
        for (index, value) in values.iter().enumerate() {
            validate_schema_nodes(value, &format!("{path}/{index}"), features)?;
        }
    } else if let JsonValue::Object(map) = value {
        features.references |= map.contains_key("$ref");
        features.definitions |= DEFINITION_TABLE_KEYS.iter().any(|key| map.contains_key(*key));
        validate_schema_assertions(map, path)?;
        if let Some(value) = map.get("type") {
            let valid = match value {
                JsonValue::String(name) => schema_type_from_str(name).is_some(),
                JsonValue::Array(names) => {
                    let mut seen = BTreeSet::new();
                    !names.is_empty() && names.iter().all(|name| {
                        name.as_str().is_some_and(|name| {
                            schema_type_from_str(name).is_some() && seen.insert(name)
                        })
                    })
                }
                _ => false,
            };
            if !valid {
                return Err(<serde_json::Error as serde::de::Error>::custom(format!(
                    "invalid JSON Schema type at {path}/type: {value}"
                )));
            }
        }
        for key in ["properties", "$defs", "definitions"] {
            if let Some(entries) = map.get(key).and_then(JsonValue::as_object) {
                for (name, child) in entries {
                    let name = name.replace('~', "~0").replace('/', "~1");
                    validate_schema_nodes(child, &format!("{path}/{key}/{name}"), features)?;
                }
            }
        }
        for key in ["items", "additionalProperties", "anyOf", "oneOf", "allOf"] {
            if let Some(child) = map.get(key) {
                validate_schema_nodes(child, &format!("{path}/{key}"), features)?;
            }
        }
    }
    Ok(())
}

fn validate_schema_assertions(
    map: &serde_json::Map<String, JsonValue>,
    path: &str,
) -> Result<(), serde_json::Error> {
    let invalid = |key: &str, reason: &str| {
        <serde_json::Error as serde::de::Error>::custom(format!(
            "invalid JSON Schema assertion at {path}/{key}: {reason}"
        ))
    };
    for key in CARDINALITY_KEYS.iter().copied().chain([
        "$ref", "minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum",
        "properties", "items", "additionalProperties",
    ]) {
        if map.get(key).is_some_and(JsonValue::is_null) {
            return Err(invalid(key, "null is not an assertion value"));
        }
    }
    for key in ["allOf", "anyOf", "oneOf", "enum"] {
        if map.get(key).is_some_and(|value| value.as_array().is_none_or(Vec::is_empty)) {
            return Err(invalid(key, "expected a nonempty array"));
        }
    }
    if map.get("multipleOf").is_some_and(|value| !value.as_f64().is_some_and(|n| n > 0.0)) {
        return Err(invalid("multipleOf", "expected a positive number"));
    }
    if let Some(value) = map.get("required") {
        let mut names = BTreeSet::new();
        if !value.as_array().is_some_and(|values| {
            values.iter().all(|value| value.as_str().is_some_and(|name| names.insert(name)))
        }) {
            return Err(invalid("required", "expected an array of unique strings"));
        }
    }
    if let Some(value) = map.get("pattern") {
        let pattern = value.as_str().ok_or_else(|| invalid("pattern", "expected a string"))?;
        // Compile with the runtime engine, without loading other schema resources.
        jsonschema::validator_for(&json!({ "pattern": pattern }))
            .map_err(|_| invalid("pattern", "invalid regular expression"))?;
    }
    Ok(())
}

fn reject_unsupported_assertions(value: &JsonValue) -> Result<(), serde_json::Error> {
    match value {
        JsonValue::Array(values) => {
            for value in values {
                reject_unsupported_assertions(value)?;
            }
        }
        JsonValue::Object(map) => {
            for key in UNSUPPORTED_ASSERTION_KEYS {
                if map.contains_key(*key) {
                    return Err(<serde_json::Error as serde::de::Error>::custom(format!(
                        "unsupported tool input schema assertion: {key}"
                    )));
                }
            }
            let mut result = Ok(());
            for_each_schema_child(map, DefinitionTraversal::Include, &mut |child| {
                if result.is_ok() {
                    result = reject_unsupported_assertions(child);
                }
            });
            result?;
        }
        _ => {}
    }
    Ok(())
}

fn deserialize_tool_input_schema(input_schema: JsonValue) -> Result<JsonSchema, serde_json::Error> {
    let schema: JsonSchema = serde_json::from_value(input_schema)?;
    if matches!(
        schema.schema_type,
        Some(JsonSchemaType::Single(JsonSchemaPrimitiveType::Null))
    ) {
        return Err(singleton_null_schema_error());
    }
    Ok(schema)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DefinitionTraversal {
    Include,
    Skip,
}

fn for_each_schema_child(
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

fn has_composition_keyword(map: &serde_json::Map<String, JsonValue>) -> bool {
    COMPOSITION_SCHEMA_KEYS
        .into_iter()
        .any(|key| map.contains_key(key))
}

/// Sanitize a JSON Schema (as serde_json::Value) so it can fit our limited
/// schema representation. This function:
/// - Ensures every typed schema object has a `"type"` when required.
/// - Preserves explicit `anyOf`, `oneOf`, and `allOf`.
/// - Preserves `$ref` and reachable local `$defs` / `definitions`.
/// - Collapses `const` into single-value `enum`.
/// - Fills required child fields for object/array schema types, including
///   nullable unions, with permissive defaults when absent.
/// - Preserves supported annotations on untyped schemas.
fn sanitize_json_schema(value: &mut JsonValue, inherited: SchemaResourceDialect) {
    match value {
        JsonValue::Bool(true) => {
            *value = json!({});
        }
        // A false schema cannot be represented; leave it for deserialization to reject.
        JsonValue::Bool(false) => {}
        JsonValue::Array(values) => {
            for value in values {
                sanitize_json_schema(value, inherited);
            }
        }
        JsonValue::Object(map) => {
            let dialect = inherited.for_schema(map);
            for key in CARDINALITY_KEYS {
                if let Some(number) = map.get(key).and_then(JsonValue::as_number)
                    && number.as_u64().is_none()
                    && let Some(number) = exact_u64_cardinality(number)
                {
                    map.insert(key.to_string(), JsonValue::Number(number.into()));
                }
            }
            if let Some(properties) = map.get_mut("properties")
                && let Some(properties_map) = properties.as_object_mut()
            {
                for value in properties_map.values_mut() {
                    sanitize_json_schema(value, dialect);
                }
            }
            if let Some(items) = map.get_mut("items") {
                sanitize_json_schema(items, dialect);
            }
            if let Some(additional_properties) = map.get_mut("additionalProperties")
                && !matches!(additional_properties, JsonValue::Bool(_))
            {
                sanitize_json_schema(additional_properties, dialect);
            }
            if let Some(value) = map.get_mut("prefixItems") {
                sanitize_json_schema(value, dialect);
            }
            for key in COMPOSITION_SCHEMA_KEYS {
                if let Some(value) = map.get_mut(key) {
                    sanitize_json_schema(value, dialect);
                }
            }
            for table in DEFINITION_TABLE_KEYS {
                sanitize_schema_table(map, table, dialect);
            }

            if let Some(const_value) = map.remove("const")
                && !matches!(dialect, SchemaResourceDialect::Draft04)
            {
                if map.contains_key("enum") {
                    let constraint = json!({"enum": [const_value]});
                    match map.entry("allOf").or_insert_with(|| json!([])) {
                        JsonValue::Array(variants) => variants.push(constraint),
                        // Optional schema fields treat null as absent during deserialization.
                        value @ JsonValue::Null => *value = json!([constraint]),
                        // Leave malformed composition for deserialization to reject.
                        _ => {}
                    }
                } else {
                    map.insert("enum".to_string(), JsonValue::Array(vec![const_value]));
                }
            }

            let schema_types = normalized_schema_types(map);
            if schema_types.is_empty() {
                map.remove("type");
                return;
            }

            write_schema_types(map, &schema_types);
            ensure_default_children_for_schema_types(map, &schema_types);
        }
        _ => {}
    }
}

/// Sanitize a schema definition table before deserializing into `JsonSchema`.
///
/// Definition tables must be objects. Codex keeps valid definition tables and
/// recursively applies the same compatibility lowering used for inline schemas,
/// but drops malformed tables so `strict: false` tool registration degrades
/// gracefully instead of failing on an unreachable or invalid definition table.
fn sanitize_schema_table(
    map: &mut serde_json::Map<String, JsonValue>,
    key: &str,
    dialect: SchemaResourceDialect,
) {
    let should_remove = match map.get_mut(key) {
        Some(JsonValue::Object(definitions)) => {
            for definition in definitions.values_mut() {
                sanitize_json_schema(definition, dialect);
            }
            false
        }
        Some(_) => true,
        None => false,
    };

    if should_remove {
        map.remove(key);
    }
}

fn ensure_default_children_for_schema_types(
    map: &mut serde_json::Map<String, JsonValue>,
    schema_types: &[JsonSchemaPrimitiveType],
) {
    if schema_types.contains(&JsonSchemaPrimitiveType::Object) && !map.contains_key("properties") {
        map.insert(
            "properties".to_string(),
            JsonValue::Object(serde_json::Map::new()),
        );
    }

    if schema_types.contains(&JsonSchemaPrimitiveType::Array) && !map.contains_key("items") {
        map.insert("items".to_string(), json!({}));
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct DefinitionPointer {
    table: &'static str,
    name: String,
}

/// Address schema positions, not arbitrary data nested in literal values.
fn for_each_addressed_schema_child<'a>(
    map: &'a serde_json::Map<String, JsonValue>,
    path: &str,
    include_definitions: bool,
    visitor: &mut impl FnMut(&'a JsonValue, String, bool),
) {
    for table in ["properties", "$defs", "definitions"] {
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
    for key in ["items", "additionalProperties"] {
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

fn validate_local_schema_pointers(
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
fn prune_unreachable_definitions(value: &mut JsonValue) {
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
    for table in ["properties", "$defs", "definitions"] {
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
    for key in ["items", "additionalProperties"] {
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

fn normalized_schema_types(
    map: &serde_json::Map<String, JsonValue>,
) -> Vec<JsonSchemaPrimitiveType> {
    let Some(schema_type) = map.get("type") else {
        return Vec::new();
    };

    match schema_type {
        JsonValue::String(schema_type) => schema_type_from_str(schema_type).into_iter().collect(),
        JsonValue::Array(schema_types) => schema_types
            .iter()
            .filter_map(JsonValue::as_str)
            .filter_map(schema_type_from_str)
            .collect(),
        _ => Vec::new(),
    }
}

fn write_schema_types(
    map: &mut serde_json::Map<String, JsonValue>,
    schema_types: &[JsonSchemaPrimitiveType],
) {
    match schema_types {
        [] => {
            map.remove("type");
        }
        [schema_type] => {
            map.insert(
                "type".to_string(),
                JsonValue::String(schema_type_name(*schema_type).to_string()),
            );
        }
        _ => {
            map.insert(
                "type".to_string(),
                JsonValue::Array(
                    schema_types
                        .iter()
                        .map(|schema_type| {
                            JsonValue::String(schema_type_name(*schema_type).to_string())
                        })
                        .collect(),
                ),
            );
        }
    }
}

const CARDINALITY_KEYS: [&str; 4] = ["minLength", "maxLength", "minItems", "maxItems"];

fn exact_u64_cardinality(number: &Number) -> Option<u64> {
    if let Some(value) = number.as_u64() {
        return Some(value);
    }
    // Keep the decimal spelling (serde_json arbitrary_precision). A float
    // conversion could round a fraction up to an integer, narrowing the schema.
    let text = number.to_string();
    let (mantissa, exponent) = text.split_once(['e', 'E']).unwrap_or((&text, "0"));
    let negative = mantissa.starts_with('-');
    let mantissa = mantissa.strip_prefix('-').unwrap_or(mantissa);
    let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{integer}{fraction}");
    let significant = digits.trim_matches('0');
    if significant.is_empty() {
        return Some(0);
    }
    if negative {
        return None;
    }
    let trailing = i64::try_from(digits.len() - digits.trim_end_matches('0').len()).ok()?;
    let fractional = i64::try_from(fraction.len()).ok()?;
    let zeroes = exponent.parse::<i64>().ok()?.checked_add(trailing)?.checked_sub(fractional)?;
    let zeroes = u32::try_from(zeroes).ok()?;
    significant.parse::<u64>().ok()?.checked_mul(10_u64.checked_pow(zeroes)?)
}

#[derive(Clone, Copy)]
pub(crate) enum SchemaResourceDialect {
    Draft04,
    Draft06Or07,
    Current,
}

impl SchemaResourceDialect {
    fn for_uri(self, dialect: Option<&str>) -> Self {
        let Some(dialect) = dialect else {
            return self;
        };
        let dialect = dialect.trim_end_matches('#');
        match dialect
            .strip_prefix("http://")
            .or_else(|| dialect.strip_prefix("https://"))
        {
            Some("json-schema.org/draft-04/schema") => Self::Draft04,
            Some("json-schema.org/draft-06/schema" | "json-schema.org/draft-07/schema") => {
                Self::Draft06Or07
            }
            _ => Self::Current,
        }
    }

    pub(crate) fn for_schema(self, schema: &serde_json::Map<String, JsonValue>) -> Self {
        self.for_uri(schema.get("$schema").and_then(JsonValue::as_str))
    }

    pub(crate) fn id_key(self) -> &'static str {
        match self {
            Self::Draft04 => "id",
            Self::Draft06Or07 | Self::Current => "$id",
        }
    }

    pub(crate) fn ignores_id(self, schema: &serde_json::Map<String, JsonValue>) -> bool {
        self.ignores_ref_siblings() && schema.contains_key("$ref")
    }

    fn ignores_ref_siblings(self) -> bool {
        !matches!(self, Self::Current)
    }
}

fn schema_type_from_str(schema_type: &str) -> Option<JsonSchemaPrimitiveType> {
    match schema_type {
        "string" => Some(JsonSchemaPrimitiveType::String),
        "number" => Some(JsonSchemaPrimitiveType::Number),
        "boolean" => Some(JsonSchemaPrimitiveType::Boolean),
        "integer" => Some(JsonSchemaPrimitiveType::Integer),
        "object" => Some(JsonSchemaPrimitiveType::Object),
        "array" => Some(JsonSchemaPrimitiveType::Array),
        "null" => Some(JsonSchemaPrimitiveType::Null),
        _ => None,
    }
}

fn schema_type_name(schema_type: JsonSchemaPrimitiveType) -> &'static str {
    match schema_type {
        JsonSchemaPrimitiveType::String => "string",
        JsonSchemaPrimitiveType::Number => "number",
        JsonSchemaPrimitiveType::Boolean => "boolean",
        JsonSchemaPrimitiveType::Integer => "integer",
        JsonSchemaPrimitiveType::Object => "object",
        JsonSchemaPrimitiveType::Array => "array",
        JsonSchemaPrimitiveType::Null => "null",
    }
}

fn singleton_null_schema_error() -> serde_json::Error {
    serde_json::Error::io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "tool input schema must not be a singleton null type",
    ))
}
