//! Recognize TypeScript files containing only erased declarations and module markers.
use std::time::{Duration, Instant};

use tree_sitter::Node;

use super::{SourceKind, parse_source, source_kind};

/// Only a complete, unambiguous parse can exempt a changed file from running.
pub fn typescript_only_types(path: &std::path::Path, bytes: &[u8]) -> bool {
    let Some(path) = path.to_str() else { return false };
    if !source_kind(path).is_some_and(SourceKind::is_typescript) {
        return false;
    }
    let Ok(source) = std::str::from_utf8(bytes) else { return false };
    if u32::try_from(source.len()).is_err()
        || source.contains(['\0', '\u{2028}', '\u{2029}'])
        || source.match_indices('\r').any(|(i, _)| source.as_bytes().get(i + 1) != Some(&b'\n'))
    {
        return false;
    }
    let deadline = Instant::now() + Duration::from_millis(50);
    let Some(tree) = parse_source(path, source, deadline) else { return false };
    let root = tree.root_node();
    if root.has_error() {
        return false;
    }
    let mut cursor = root.walk();
    let mut declares = false;
    for statement in root.named_children(&mut cursor) {
        if Instant::now() >= deadline {
            return false;
        }
        match statement.kind() {
            "comment" => continue,
            "empty_statement" => {}
            "import_statement" | "export_statement" if type_module_statement(statement) => {}
            _ if erased_declaration(statement) => {}
            _ => return false,
        }
        declares = true;
    }
    declares && Instant::now() < deadline
}

fn erased_declaration(node: Node<'_>) -> bool {
    // Across a line break a contextual keyword such as `declare` may instead
    // be an expression followed by a real declaration.
    let mut cursor = node.walk();
    matches!(node.kind(), "type_alias_declaration" | "interface_declaration" | "ambient_declaration")
        && node.children(&mut cursor).filter(|part| part.kind() != "comment").nth(1)
            .is_some_and(|next| next.start_position().row == node.start_position().row)
}

fn type_module_statement(node: Node<'_>) -> bool {
    if let Some(declaration) = node.child_by_field_name("declaration") {
        return erased_declaration(declaration);
    }
    let mut cursor = node.walk();
    let mut parts = node.children(&mut cursor).filter(|part| part.kind() != "comment");
    // A modifier is a direct `type` token, not an imported binding named `type`.
    match parts.nth(1) {
        Some(part) if part.kind() == "type" => parts.next().is_some_and(|clause| {
            matches!(clause.kind(), "import_clause" | "import_require_clause" | "export_clause")
        }),
        // Local `export {}` and local type specifiers have no effect. A
        // `from` clause or inline type imports can still load another module.
        Some(clause) if clause.kind() == "export_clause" && node.child_by_field_name("source").is_none() => {
            let mut cursor = clause.walk();
            clause.named_children(&mut cursor).all(|item| {
                item.kind() == "comment" || item.kind() == "export_specifier"
                    && item.child(0).is_some_and(|token| token.kind() == "type")
            })
        }
        _ => false,
    }
}
