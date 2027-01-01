//! Finds which names Python functions define, since any assignment makes a name local.

use tree_sitter::Node;

use super::super::builder::Builder;
use super::super::graph::VarKind;
use super::super::syntax::children;
use super::super::syntax::field;

const BUILTINS: &[&str] = &[
    "ArithmeticError", "AssertionError", "AttributeError", "BaseException", "Ellipsis", "Exception", "FileExistsError",
    "FileNotFoundError", "ImportError", "IndexError", "KeyError", "KeyboardInterrupt", "LookupError", "NotImplemented",
    "NotImplementedError", "OSError", "PermissionError", "RuntimeError", "StopIteration", "SyntaxError", "SystemExit", "TimeoutError",
    "TypeError", "UnicodeDecodeError", "UnicodeError", "ValueError", "ZeroDivisionError", "__file__", "__name__", "abs", "all", "any", "bool",
    "bytearray", "bytes", "callable", "chr", "classmethod", "dict", "enumerate", "filter", "float", "format", "frozenset",
    "getattr", "hasattr", "hash", "id", "int", "isinstance", "issubclass", "iter", "len", "list", "map", "max", "min", "next",
    "object", "open", "ord", "print", "property", "range", "repr", "reversed", "round", "set", "setattr", "sorted", "staticmethod",
    "str", "sum", "super", "tuple", "type", "zip",
];

pub(super) fn is_definition(b: &Builder<'_>, name: &str) -> bool {
    BUILTINS.contains(&name) || b.definitions.contains(name)
}

/// The names that an import statement brings in.
pub(super) fn imported<'s, 't>(b: &Builder<'s>, node: Node<'t>) -> Vec<(Node<'t>, &'s str)> {
    let mut cursor = node.walk();
    node.children_by_field_name("name", &mut cursor)
        .map(|name| match field(name, "alias") {
            Some(alias) => (alias, b.text(alias)),
            // `import a.b` binds `a`.
            None => (name, b.text(name).split('.').next().unwrap_or_default()),
        })
        .collect()
}

/// Imports, functions and classes at the top of the file do not change.
pub(super) fn collect_definitions(b: &mut Builder<'_>, root: Node<'_>) {
    let mut open = children(root);
    while let Some(node) = open.pop() {
        match node.kind() {
            "import_statement" | "import_from_statement" => {
                let names: Vec<&str> = imported(b, node).into_iter().map(|(_, name)| name).collect();
                b.definitions.extend(names);
            }
            "function_definition" | "class_definition" => {
                if let Some(name) = field(node, "name") {
                    b.definitions.insert(b.text(name));
                }
            }
            "decorated_definition" => open.extend(field(node, "definition")),
            "try_statement" | "if_statement" | "block" | "except_clause" | "else_clause" => open.extend(children(node)),
            _ => {}
        }
    }
}

/// Declare the names an assignment target binds. Attributes and elements are not names.
pub(super) fn declare_target(b: &mut Builder<'_>, target: Node<'_>) {
    let mut open = vec![target];
    while let Some(node) = open.pop() {
        match node.kind() {
            "identifier" => declare_once(b, node),
            "pattern_list" | "tuple_pattern" | "list_pattern" | "list_splat_pattern" | "as_pattern_target" | "tuple" | "list"
            | "parenthesized_expression" | "expression_list" | "list_splat" => open.extend(children(node)),
            _ => {}
        }
    }
}

fn declare_once(b: &mut Builder<'_>, node: Node<'_>) {
    let name = b.text(node);
    if b.scopes.last().is_some_and(|scope| !scope.contains_key(name)) {
        b.declare(name, VarKind::Local);
    }
}

pub(super) fn declare_parameter(b: &mut Builder<'_>, parameter: Node<'_>, kind: VarKind) {
    if let Some(name) = parameter_name(parameter) {
        b.declare(b.text(name), kind);
    }
}

/// The identifier inside `name: type = default`, `*name` or `**name`.
pub(super) fn parameter_name(parameter: Node<'_>) -> Option<Node<'_>> {
    let mut node = parameter;
    while node.kind() != "identifier" {
        node = field(node, "name").or_else(|| children(node).first().copied())?;
    }
    Some(node)
}

/// Declare every name that `body` assigns outside its nested functions and classes.
pub(super) fn declare_locals(b: &mut Builder<'_>, body: Node<'_>) {
    let mut shared = Vec::new();
    let mut open = vec![body];
    while let Some(node) = open.pop() {
        match node.kind() {
            "lambda" => continue,
            "function_definition" | "class_definition" => {
                if let Some(name) = field(node, "name") {
                    declare_once(b, name);
                }
                continue;
            }
            "assignment" | "augmented_assignment" | "for_statement" => {
                if let Some(left) = field(node, "left") {
                    declare_target(b, left);
                }
            }
            "named_expression" => {
                if let Some(name) = field(node, "name") {
                    declare_once(b, name);
                }
            }
            "as_pattern_target" => declare_target(b, node),
            "import_statement" | "import_from_statement" => {
                for (_, name) in imported(b, node) {
                    b.declare(name, VarKind::Local);
                }
                continue;
            }
            "case_pattern" => {
                let mut names = Vec::new();
                captures(b, node, &mut names);
                for name in names {
                    declare_once(b, name);
                }
                continue;
            }
            "global_statement" | "nonlocal_statement" => {
                let global = node.kind() == "global_statement";
                shared.extend(children(node).into_iter().map(|name| (b.text(name), global)));
                continue;
            }
            _ => {}
        }
        open.extend(children(node));
    }
    for (name, global) in shared {
        if let Some(scope) = b.scopes.last_mut() {
            scope.remove(name);
        }
        if global {
            let var = b.outer(name);
            if let Some(scope) = b.scopes.last_mut() {
                scope.insert(name, var);
            }
        }
    }
}

/// The names that a `case` pattern captures. A dotted name is compared, not captured.
pub(super) fn captures<'t>(b: &Builder<'_>, pattern: Node<'t>, names: &mut Vec<Node<'t>>) {
    let mut open = vec![pattern];
    while let Some(node) = open.pop() {
        let parts = children(node);
        match node.kind() {
            "dotted_name" => {
                if let [only] = parts[..]
                    && b.text(only) != "_"
                {
                    names.push(only);
                }
            }
            // The first part names the class or the attribute.
            "class_pattern" | "keyword_pattern" => open.extend(parts.into_iter().skip(1)),
            "identifier" => names.push(node),
            _ => open.extend(parts),
        }
    }
}
