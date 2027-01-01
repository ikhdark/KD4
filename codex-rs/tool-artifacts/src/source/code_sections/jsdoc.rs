//! Owns which JSDoc comment belongs to a JavaScript or TypeScript item.

use tree_sitter::Node;

struct Comment {
    byte: usize,
    line: usize,
    last_row: usize,
    /// Nothing else precedes it on its first line. After other code it describes that code.
    own_line: bool,
}

/// The walk visits a comment directly before the statement that follows it, so one
/// comment and one documented statement at a time are enough.
#[derive(Default)]
pub(super) struct LeadingDoc {
    pending: Option<Comment>,
    /// Where the documented statement starts. An item can be a node inside that statement.
    documented: Option<(usize, Comment)>,
    decorator_end: usize,
}

impl LeadingDoc {
    /// Call for every node in walk order.
    pub(super) fn observe(&mut self, node: Node<'_>, source: &str) {
        if node.start_byte() < self.decorator_end {
            return;
        }
        let start = node.start_position();
        // A blank line separates a file header or section title from the next item.
        let pending = self.pending.take().filter(|comment| start.row <= comment.last_row + 1);
        let last_row = node.end_position().row;
        match node.kind() {
            "comment" => {
                let text = &source[node.byte_range()];
                self.pending = if text.starts_with("/**") && !text.starts_with("/***") && text != "/**/" {
                    let byte = node.start_byte();
                    let own_line = source.get(byte.saturating_sub(start.column)..byte)
                        .is_some_and(|before| before.trim().is_empty());
                    Some(Comment { byte, line: start.row + 1, last_row, own_line })
                } else {
                    // Such as a linter directive between the two.
                    pending.map(|comment| Comment { last_row, ..comment })
                };
            }
            // The TypeScript grammar puts a method's decorators before it, not inside it.
            "decorator" if pending.is_some() => {
                self.decorator_end = node.end_byte();
                self.pending = pending.map(|comment| Comment { last_row, ..comment });
            }
            _ => {
                if let Some(comment) = pending.filter(|comment| comment.own_line || comment.last_row == start.row) {
                    self.documented = Some((node.start_byte(), comment));
                }
            }
        }
    }

    /// Byte and line where the comment directly before `statement` starts.
    pub(super) fn start_for(&self, statement: Node<'_>) -> Option<(usize, usize)> {
        let (start, comment) = self.documented.as_ref()?;
        (*start == statement.start_byte()).then_some((comment.byte, comment.line))
    }
}
