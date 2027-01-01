//! Reads the attributes and documentation in front of a Rust item.

use tree_sitter::Node;

use super::Context;
use super::Walk;
use crate::extract::tree::column;
use crate::extract::tree::line;
use crate::extract::tree::named_children;
use crate::extract::tree::text;
use crate::facts::Reference;
use crate::facts::ReferenceKind;

/// Attributes whose target runs without any caller in the source.
const ENTRY_ATTRIBUTES: [&str; 9] = [
    "no_mangle",
    "export_name",
    "panic_handler",
    "global_allocator",
    "proc_macro",
    "proc_macro_attribute",
    "proc_macro_derive",
    "used",
    "start",
];

/// Everything between the previous item and this one that belongs to this one.
#[derive(Default)]
pub(super) struct ItemPrefix<'tree, 's> {
    pub(super) start: Option<Node<'tree>>,
    pub(super) doc: String,
    pub(super) test: bool,
    pub(super) entry: bool,
    pub(super) exported_macro: bool,
    pub(super) path: Option<&'s str>,
    attributes: Vec<Node<'tree>>,
}

impl<'tree, 's> ItemPrefix<'tree, 's> {
    /// Returns false when the node is the item itself.
    pub(super) fn observe(&mut self, node: Node<'tree>, source: &'s str) -> bool {
        match node.kind() {
            "line_comment" | "block_comment" => {
                let written = text(node, source);
                let documentation = written
                    .strip_prefix("///")
                    .or_else(|| written.strip_prefix("/**").map(|rest| rest.trim_end_matches("*/")));
                if let Some(documentation) = documentation {
                    self.start.get_or_insert(node);
                    self.doc.push_str(documentation.trim());
                    self.doc.push(' ');
                }
            }
            "attribute_item" => {
                self.start.get_or_insert(node);
                self.attribute(node, source);
            }
            "inner_attribute_item" => {}
            _ => return false,
        }
        true
    }

    fn attribute(&mut self, node: Node<'tree>, source: &'s str) {
        let Some(attribute) = named_children(node).into_iter().find(|child| child.kind() == "attribute") else {
            return;
        };
        self.attributes.push(attribute);
        let written = text(attribute, source);
        let name_end = written.find(|ch: char| !(ch.is_alphanumeric() || matches!(ch, '_' | ':')));
        let (path, rest) = written.split_at(name_end.unwrap_or(written.len()));
        let name = path.rsplit("::").next().unwrap_or(path);
        match name {
            "cfg" | "cfg_attr" => self.test |= mentions(rest, "test") && !rest.contains("not(test"),
            "path" => {
                self.path = rest.split('"').nth(1);
            }
            "macro_export" => self.exported_macro = true,
            "unsafe" => {
                self.entry |= ENTRY_ATTRIBUTES.iter().any(|entry| mentions(rest, entry));
            }
            _ => {
                self.test |= name == "test" || name.ends_with("_test") || name == "rstest" || name == "test_case";
                self.entry |= ENTRY_ATTRIBUTES.contains(&name);
            }
        }
    }
}

fn mentions(text: &str, word: &str) -> bool {
    text.split(|ch: char| !(ch.is_alphanumeric() || ch == '_')).any(|token| token == word)
}

/// Attributes of derive macros whose arguments hold Rust expressions: error texts and
/// command line arguments.
const EXPRESSION_ATTRIBUTES: [&str; 4] = ["error", "arg", "command", "value"];

/// Attribute arguments whose string is the path of a function.
const FUNCTION_ARGUMENTS: [&str; 9] = [
    "default",
    "with",
    "serialize_with",
    "deserialize_with",
    "schema_with",
    "skip_serializing_if",
    "value_parser",
    "default_value_t",
    "transform",
];

impl<'s> Walk<'s, '_> {
    /// `#[serde(default = "path::to::function")]` runs that function.
    fn named_in_strings(&mut self, tokens: Node<'_>, schema: bool, context: &Context) {
        let mut argument = "";
        let mut cursor = tokens.walk();
        for token in tokens.children(&mut cursor) {
            match token.kind() {
                // `default` is a keyword to the parser.
                "identifier" | "default" => argument = self.text(token),
                "string_literal" if FUNCTION_ARGUMENTS.contains(&argument) => {
                    let path = self.text(token).trim_matches('"');
                    if argument == "with" && schema {
                        self.type_in_string(token, path, context);
                        continue;
                    }
                    let (qualifier, name) = match path.rsplit_once("::") {
                        Some((qualifier, name)) => (Some(qualifier), name),
                        None => (None, path),
                    };
                    // `with = "module"` names a module with both functions.
                    let names = if argument == "with" { vec!["serialize", "deserialize"] } else { vec![name] };
                    let qualifier = if argument == "with" { Some(path) } else { qualifier };
                    for name in names {
                        let reference = Reference {
                            name: self.builder.intern(name),
                            qualifier: qualifier.map(|qualifier| self.builder.intern(qualifier)),
                            receiver: None,
                            kind: ReferenceKind::Value,
                            arguments: None,
                            scope: context.scope,
                            line: line(token),
                            column: column(token) + 1,
                        };
                        self.builder.facts.references.push(reference);
                    }
                    argument = "";
                }
                _ => {}
            }
        }
    }

    /// `#[schemars(with = "Option<path::Type>")]` uses the type.
    fn type_in_string(&mut self, token: Node<'_>, written: &str, context: &Context) {
        for path in written.split(|ch: char| !(ch.is_alphanumeric() || matches!(ch, '_' | ':'))) {
            let (qualifier, name) = match path.rsplit_once("::") {
                Some((qualifier, name)) => (Some(qualifier), name),
                None => (None, path),
            };
            if name.is_empty() || super::types::is_prelude(name) {
                continue;
            }
            let reference = Reference {
                name: self.builder.intern(name),
                qualifier: qualifier.map(|qualifier| self.builder.intern(qualifier)),
                receiver: None,
                kind: ReferenceKind::Type,
                arguments: None,
                scope: context.scope,
                line: line(token),
                column: column(token) + 1,
            };
            self.builder.facts.references.push(reference);
        }
    }

    /// Derives and attribute macros are uses of those macros.
    pub(super) fn attribute_references(&mut self, prefix: &ItemPrefix<'_, 's>, context: &Context) {
        for attribute in &prefix.attributes {
            let mut derive = false;
            let schema = self.text(*attribute).starts_with("schemars");
            let expressions = EXPRESSION_ATTRIBUTES.iter().any(|name| {
                self.text(*attribute).strip_prefix(name).is_some_and(|rest| rest.starts_with('('))
            });
            for child in named_children(*attribute) {
                match child.kind() {
                    "identifier" => {
                        derive = self.text(child) == "derive";
                        if !derive {
                            self.reference(ReferenceKind::Macro, child, None, None, None, context);
                        }
                    }
                    "token_tree" if derive => {
                        for name in named_children(child) {
                            if name.kind() == "identifier" {
                                self.reference(ReferenceKind::Macro, name, None, None, None, context);
                            }
                        }
                    }
                    "token_tree" => {
                        self.named_in_strings(child, schema, context);
                        if expressions {
                            self.tokens(child, context);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}
