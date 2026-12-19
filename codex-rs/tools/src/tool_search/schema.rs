use crate::JsonSchema;
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::collections::VecDeque;

use super::append_activation_description;
use super::identifier_search_words;
use super::push_search_part;

pub fn schema_search_text(schema: &JsonSchema) -> String {
    let mut parts = String::new();
    append_schema_search_text(schema, &mut parts, None);
    parts
}

const SCHEMA_SEARCH_MAX_BYTES: usize = 8192;
const SCHEMA_SEARCH_MAX_NODES: usize = 512;
const SCHEMA_SEARCH_MAX_DEPTH: usize = 16;

pub(super) fn append_schema_search_text(schema: &JsonSchema, text: &mut String, tool_name: Option<&str>) {
    let start = text.len();
    let mut evidence = SchemaSearchEvidence {
        text,
        start,
        budget: SCHEMA_SEARCH_MAX_NODES,
        tool_name,
        unresolved_resource_reference: false,
        references: VecDeque::new(),
        definitions: VecDeque::new(),
    };
    evidence.append_schema(schema, 0, false);
    evidence.append_referenced_definitions(schema);
}

// Resolve common root pointers without traversing unrelated definitions.
// Leave anchors, URI-encoded pointers, and other resource-sensitive cases
// to the existing bounded conservative scan.
fn direct_definition_reference<'a>(
    root: &'a JsonSchema,
    reference: &str,
) -> Option<(&'a str, &'a JsonSchema)> {
    if reference.len() > SCHEMA_SEARCH_MAX_BYTES {
        return None;
    }
    let (keyword, name) = reference.strip_prefix("#/")?.split_once('/')?;
    if name.contains(['/', '~', '%']) {
        return None;
    }
    let definitions = match keyword {
        "$defs" => root.defs.as_ref()?,
        "definitions" => root.definitions.as_ref()?,
        _ => return None,
    };
    definitions
        .get_key_value(name)
        .map(|(name, schema)| (name.as_str(), schema))
}

struct SchemaSearchEvidence<'a, 'text> {
    text: &'text mut String,
    start: usize,
    budget: usize,
    tool_name: Option<&'a str>,
    references: VecDeque<&'a str>,
    definitions: VecDeque<(&'a BTreeMap<String, JsonSchema>, usize)>,
    unresolved_resource_reference: bool,
}

impl<'a> SchemaSearchEvidence<'a, '_> {
    fn bytes(&self) -> usize {
        self.text.len() - self.start
    }

    fn has_budget(&self) -> bool {
        self.budget != 0 && self.bytes() < SCHEMA_SEARCH_MAX_BYTES
    }

    fn take_node(&mut self, depth: usize) -> bool {
        if depth > SCHEMA_SEARCH_MAX_DEPTH || !self.has_budget() {
            return false;
        }
        self.budget -= 1;
        true
    }

    fn fits(&self, part: &str) -> bool {
        let separator = if self.text.is_empty() { 0 } else { 1 };
        part.len() <= SCHEMA_SEARCH_MAX_BYTES.saturating_sub(self.bytes() + separator)
    }

    fn push(&mut self, part: &str) {
        // Do not scan or tokenize a single large literal or partial instruction.
        if self.fits(part) {
            push_search_part(self.text, part);
        }
    }

    fn append_identifier(&mut self, name: &str) {
        if !self.fits(name) {
            return;
        }
        self.push(name);
        // Ordinary lowercase names already tokenize correctly; avoid duplicates.
        if name.bytes().any(|byte| byte == b'_' || byte.is_ascii_uppercase()) {
            let words = identifier_search_words(name);
            if words != name {
                self.push(&words);
            }
        }
    }

    fn append_referenced_definitions(&mut self, root: &'a JsonSchema) {
        let mut indexed = HashSet::<*const JsonSchema>::new();
        while self.has_budget() {
            let Some(reference) = self.references.pop_front() else {
                break;
            };
            if reference == "#" {
                continue;
            }
            if let Some((name, schema)) = direct_definition_reference(root, reference) {
                if indexed.insert(std::ptr::from_ref(schema)) {
                    if !self.take_node(1) {
                        break;
                    }
                    self.append_identifier(name);
                    self.append_schema(schema, 1, false);
                }
            } else {
                self.unresolved_resource_reference = true;
            }
        }
        if self.unresolved_resource_reference {
            while self.has_budget() {
                let Some((definitions, depth)) = self.definitions.pop_front() else {
                    break;
                };
                for (name, schema) in definitions {
                    if !self.take_node(depth) {
                        break;
                    }
                    if indexed.insert(std::ptr::from_ref(schema)) {
                        self.append_identifier(name);
                        self.append_schema(schema, depth, false);
                    }
                }
            }
        }
    }

    fn append_schema(&mut self, schema: &'a JsonSchema, depth: usize, nested_resource: bool) {
        if !self.take_node(depth) {
            return;
        }
        // Legacy Draft 04 id can also reset the resource root. Prefer
        // bounded fallback over resolving its pointers against the parent.
        let nested_resource = nested_resource || (depth != 0
            && (schema.schema_id.is_some() || schema.legacy_schema_id.is_some()));
        if let Some(schema_ref) = &schema.schema_ref {
            if nested_resource {
                self.unresolved_resource_reference = true;
            } else {
                self.references.push_back(schema_ref);
            }
            self.push(schema_ref);
        }
        if let Some(description) = &schema.description
            && self.fits(description)
        {
            if self.tool_name.is_some() {
                let start = self.text.len();
                append_activation_description(description, self.text, self.tool_name);
                if self.bytes() > SCHEMA_SEARCH_MAX_BYTES {
                    self.text.truncate(start);
                }
            } else {
                self.push(description);
            }
        }
        if let Some(required) = &schema.required {
            for name in required {
                if !self.take_node(depth) {
                    break;
                }
                self.append_identifier(name);
            }
        }
        if let Some(values) = &schema.enum_values {
            for value in values {
                if !self.has_budget() || depth == SCHEMA_SEARCH_MAX_DEPTH {
                    break;
                }
                self.append_json(value, depth + 1);
            }
        }
        for value in [
            schema.minimum.as_ref(),
            schema.maximum.as_ref(),
            schema.exclusive_minimum.as_ref(),
            schema.exclusive_maximum.as_ref(),
            schema.multiple_of.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if !self.take_node(depth) {
                break;
            }
            self.push(&value.to_string());
        }
        if depth == SCHEMA_SEARCH_MAX_DEPTH || !self.has_budget() {
            return;
        }
        let child_depth = depth + 1;
        if let Some(properties) = &schema.properties {
            for (name, schema) in properties {
                if !self.take_node(child_depth) {
                    break;
                }
                self.append_identifier(name);
                self.append_schema(schema, child_depth, nested_resource);
            }
        }
        if let Some(items) = &schema.items {
            self.append_schema(items, child_depth, nested_resource);
        }
        if let Some(crate::AdditionalProperties::Schema(schema)) = &schema.additional_properties {
            self.append_schema(schema, child_depth, nested_resource);
        }
        for variants in [&schema.any_of, &schema.one_of, &schema.all_of]
            .into_iter()
            .flatten()
        {
            for variant in variants {
                if !self.has_budget() {
                    break;
                }
                self.append_schema(variant, child_depth, nested_resource);
            }
        }
        for definitions in [&schema.defs, &schema.definitions].into_iter().flatten() {
            self.definitions.push_back((definitions, child_depth));
        }
    }

    fn append_json(&mut self, value: &serde_json::Value, depth: usize) {
        if !self.take_node(depth) {
            return;
        }
        match value {
            serde_json::Value::Null => self.push("null"),
            serde_json::Value::Bool(value) => self.push(if *value { "true" } else { "false" }),
            serde_json::Value::Number(value) => self.push(&value.to_string()),
            serde_json::Value::String(value) => self.push(value),
            serde_json::Value::Array(values) => {
                for value in values {
                    if !self.has_budget() || depth == SCHEMA_SEARCH_MAX_DEPTH {
                        break;
                    }
                    self.append_json(value, depth + 1);
                }
            }
            serde_json::Value::Object(values) => {
                for (name, value) in values {
                    if !self.take_node(depth + 1) {
                        break;
                    }
                    self.push(name);
                    self.append_json(value, depth + 1);
                }
            }
        }
    }
}
