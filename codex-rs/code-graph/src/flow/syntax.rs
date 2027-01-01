//! Reads names, positions and line ranges out of the syntax tree.

use tree_sitter::Node;

use super::FlowError;

/// A statement longer than this is shown part by part instead of as a whole.
const WHOLE_STATEMENT_LINES: u32 = 8;

pub(super) fn text<'s>(node: Node<'_>, source: &'s str) -> &'s str {
    source.get(node.byte_range()).unwrap_or_default()
}

pub(super) fn field<'t>(node: Node<'t>, name: &str) -> Option<Node<'t>> {
    node.child_by_field_name(name)
}

/// Named children without comments.
pub(super) fn children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).filter(|child| !child.is_extra()).collect()
}

pub(super) fn child_of_kind<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    node.children(&mut cursor).find(|child| child.kind() == kind)
}

/// `(a, b) = (x, y)` as pairs of target and element, when both sides have the same plain shape.
pub(super) fn pairs<'t>(targets: Node<'t>, values: Node<'t>) -> Option<Vec<(Node<'t>, Node<'t>)>> {
    let is_list = |node: Node<'_>| {
        matches!(
            node.kind(),
            "tuple_pattern" | "tuple_expression" | "array_pattern" | "array" | "pattern_list" | "expression_list" | "tuple"
                | "list" | "list_pattern"
        )
    };
    if !is_list(targets) || !is_list(values) {
        return None;
    }
    let (targets, values) = (children(targets), children(values));
    let is_plain = |node: &Node<'_>| {
        !matches!(node.kind(), "remaining_field_pattern" | "rest_pattern" | "spread_element" | "list_splat_pattern" | "list_splat")
    };
    (targets.len() == values.len() && targets.iter().chain(&values).all(is_plain))
        .then(|| targets.into_iter().zip(values).collect())
}

/// One-based.
pub(super) fn line(node: Node<'_>) -> u32 {
    node.start_position().row as u32 + 1
}

/// One-based line of the node's last byte.
pub(super) fn end_line(node: Node<'_>) -> u32 {
    let (start, end) = (node.start_position(), node.end_position());
    (if end.column == 0 && end.row > start.row { end.row - 1 } else { end.row }) as u32 + 1
}

/// One-based, in bytes.
pub(super) fn column(node: Node<'_>) -> u32 {
    node.start_position().column as u32 + 1
}

/// The lines a step is shown with.
#[derive(Clone, Copy, Debug)]
pub(super) struct Lines {
    pub start: u32,
    pub end: u32,
    /// The statement is too long to show whole: each part gets its own lines.
    pub split: bool,
}

/// Where blocks and assignments start, in source order.
#[derive(Default)]
pub(super) struct Layout {
    /// Blocks that reach past the line their parent starts on.
    blocks: Vec<usize>,
    /// Everything that can write a variable in the middle of an expression.
    writers: Vec<usize>,
}

fn any_in(starts: &[usize], node: Node<'_>) -> bool {
    let first = starts.partition_point(|&start| start < node.start_byte());
    starts.get(first).is_some_and(|&start| start < node.end_byte())
}

impl Layout {
    pub fn scan(function: Node<'_>, deadline: std::time::Instant) -> Result<Self, FlowError> {
        let mut layout = Self::default();
        let mut cursor = function.walk();
        let mut parent_rows = vec![function.start_position().row];
        let mut visited = 0u32;
        loop {
            let node = cursor.node();
            visited += 1;
            if visited.is_multiple_of(4096) && std::time::Instant::now() >= deadline {
                return Err(FlowError::DeadlineExceeded);
            }
            match node.kind() {
                "block" | "match_block" | "statement_block" | "switch_body" | "class_body" => {
                    layout.writers.push(node.start_byte());
                    if parent_rows.last().is_some_and(|&row| node.end_position().row > row) {
                        layout.blocks.push(node.start_byte());
                    }
                }
                "assignment_expression" | "compound_assignment_expr" | "augmented_assignment_expression"
                | "update_expression" | "named_expression" => layout.writers.push(node.start_byte()),
                _ => {}
            }
            if cursor.goto_first_child() {
                parent_rows.push(node.start_position().row);
                continue;
            }
            while !cursor.goto_next_sibling() {
                parent_rows.pop();
                if !cursor.goto_parent() {
                    return Ok(layout);
                }
            }
        }
    }

    pub fn has_block(&self, node: Node<'_>) -> bool {
        any_in(&self.blocks, node)
    }

    pub fn has_writer(&self, node: Node<'_>) -> bool {
        any_in(&self.writers, node)
    }

    /// The lines of a statement, or of a header that ends with `last`.
    pub fn lines(&self, start: u32, last: Node<'_>, whole: Node<'_>) -> Lines {
        let end = end_line(last);
        let split = self.has_block(whole) || end - start.min(end) >= WHOLE_STATEMENT_LINES;
        Lines { start, end: if split { start } else { end }, split }
    }
}
