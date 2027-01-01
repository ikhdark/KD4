//! Finds which names JavaScript scopes declare before their code runs.

use tree_sitter::Node;

use super::super::builder::Builder;
use super::super::graph::VarKind;
use super::super::syntax::children;
use super::super::syntax::field;

const GLOBALS: &[&str] = &[
    "AbortController", "Array", "ArrayBuffer", "Atomics", "BigInt", "Boolean", "Buffer", "DataView", "Date", "Error", "Infinity", "Intl", "JSON",
    "Map", "Math", "NaN", "Number", "Object", "Promise", "Proxy", "RangeError", "Reflect", "RegExp", "Set", "String",
    "Symbol", "SyntaxError", "TypeError", "URL", "URLSearchParams", "Uint8Array", "WeakMap", "WeakRef", "WeakSet", "arguments", "console", "exports", "module", "require",
    "undefined",
];

/// Whether an unknown name is part of the language or a fixed definition of the file.
pub(super) fn is_definition(b: &Builder<'_>, name: &str) -> bool {
    GLOBALS.contains(&name) || b.definitions.contains(name)
}

/// Imports, functions and classes at the top of the file do not change.
pub(super) fn collect_definitions(b: &mut Builder<'_>, root: Node<'_>) {
    for node in children(root) {
        let node = if node.kind() == "export_statement" { field(node, "declaration").unwrap_or(node) } else { node };
        match node.kind() {
            "import_statement" => {
                let mut open = children(node);
                while let Some(part) = open.pop() {
                    if part.kind() == "identifier" {
                        b.definitions.insert(b.text(part));
                    } else {
                        open.extend(children(part));
                    }
                }
            }
            "function_declaration" | "generator_function_declaration" | "class_declaration" | "enum_declaration"
            | "abstract_class_declaration" => {
                if let Some(name) = field(node, "name") {
                    b.definitions.insert(b.text(name));
                }
            }
            _ => {}
        }
    }
}

/// Declare every name that a pattern binds.
pub(super) fn declare(b: &mut Builder<'_>, pattern: Node<'_>, kind: VarKind) {
    let mut open = vec![pattern];
    while let Some(node) = open.pop() {
        match node.kind() {
            "identifier" | "shorthand_property_identifier_pattern" => {
                b.declare(b.text(node), kind);
            }
            "pair_pattern" => open.extend(field(node, "value")),
            "assignment_pattern" | "object_assignment_pattern" => open.extend(field(node, "left")),
            "required_parameter" | "optional_parameter" => open.extend(field(node, "pattern")),
            "object_pattern" | "array_pattern" | "rest_pattern" => open.extend(children(node)),
            _ => {}
        }
    }
}

/// Declare what one statement adds to its block.
pub(super) fn declare_statement(b: &mut Builder<'_>, node: Node<'_>) {
    match node.kind() {
        "lexical_declaration" => {
            for declarator in children(node) {
                if let Some(name) = field(declarator, "name") {
                    declare(b, name, VarKind::Local);
                }
            }
        }
        "function_declaration" | "generator_function_declaration" | "class_declaration" | "abstract_class_declaration" => {
            if let Some(name) = field(node, "name") {
                b.declare(b.text(name), VarKind::Local);
            }
        }
        "export_statement" => {
            if let Some(inner) = field(node, "declaration") {
                declare_statement(b, inner);
            }
        }
        _ => {}
    }
}

/// Declare the `var` names of a function, wherever they are written.
pub(super) fn hoist_vars(b: &mut Builder<'_>, body: Node<'_>) {
    let mut open = vec![body];
    while let Some(node) = open.pop() {
        match node.kind() {
            "variable_declaration" => {
                for declarator in children(node) {
                    if let Some(name) = field(declarator, "name") {
                        declare(b, name, VarKind::Local);
                    }
                }
            }
            "for_in_statement" if field(node, "kind").is_some_and(|kind| b.text(kind) == "var") => {
                if let Some(left) = field(node, "left") {
                    declare(b, left, VarKind::Local);
                }
                open.extend(field(node, "body"));
            }
            kind if kind.ends_with("_statement") || matches!(
                kind, "statement_block" | "else_clause" | "switch_body" | "switch_case" | "switch_default" | "catch_clause" | "finally_clause"
            ) => open.extend(children(node)),
            _ => {}
        }
    }
}
