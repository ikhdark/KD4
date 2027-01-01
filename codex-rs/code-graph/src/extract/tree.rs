//! Small syntax tree helpers that every extractor shares.

use tree_sitter::Node;

pub(super) mod lexical;

pub(super) fn text<'s>(node: Node<'_>, source: &'s str) -> &'s str {
    source.get(node.byte_range()).unwrap_or_default()
}

pub(super) fn field<'tree>(node: Node<'tree>, name: &str) -> Option<Node<'tree>> {
    node.child_by_field_name(name)
}

pub(super) fn named_children<'tree>(node: Node<'tree>) -> Vec<Node<'tree>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

/// One-based line.
pub(super) fn line(node: Node<'_>) -> u32 {
    node.start_position().row as u32 + 1
}

/// The one-based line of the node's last byte. A node that ends with a newline
/// ends on the line before the parser's end position.
pub(super) fn end_line(node: Node<'_>) -> u32 {
    let end = node.end_position();
    let row = if end.column == 0 && end.row > node.start_position().row { end.row - 1 } else { end.row };
    row as u32 + 1
}

pub(super) fn column(node: Node<'_>) -> u32 {
    node.start_position().column as u32 + 1
}

/// The declaration in front of its body.
pub(super) fn header<'s>(start: usize, node: Node<'_>, source: &'s str) -> &'s str {
    let end = field(node, "body").map_or(node.end_byte(), |body| body.start_byte());
    source.get(start..end).unwrap_or_default().trim_end()
}
