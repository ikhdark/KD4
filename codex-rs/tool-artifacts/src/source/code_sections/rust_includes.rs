//! Literal file operands only. Token trees in arbitrary macros (notably
//! stringify!) are not evidence that their contents are evaluated.
use super::rust_attributes::rust_string_value;
use std::path::{Path, PathBuf};
use std::time::Instant;
use tree_sitter::Node;

fn significant(node: &Node<'_>) -> bool {
    !matches!(node.kind(), "line_comment" | "block_comment")
}

fn operand(args: Node<'_>, source: &str, deadline: Instant) -> Option<String> {
    let mut cursor = args.walk();
    let mut tokens = args.children(&mut cursor).filter(significant);
    tokens.next()?; // opening delimiter
    let literal = tokens.next()?;
    let mut close = tokens.next()?;
    if close.kind() == "," {
        close = tokens.next()?;
    }
    if !matches!(close.kind(), ")" | "]" | "}") || tokens.next().is_some()
        || !source[literal.byte_range()].starts_with(['"', 'r'])
    {
        return None;
    }
    rust_string_value(literal, source, deadline).filter(|path| !path.is_empty() && !path.contains('\0'))
}

pub(super) fn collect(
    node: Node<'_>, source: &str, file: &Path, deadline: Instant,
    paths: &mut Vec<PathBuf>, mut charge: impl FnMut(usize) -> Option<()>,
) -> Option<()> {
    let Some(name) = node.child_by_field_name("macro") else { return Some(()) };
    let name = &source[name.byte_range()];
    let name = name.strip_prefix("std::").or_else(|| name.strip_prefix("core::")).unwrap_or(name);
    let include = |name: &str| matches!(name, "include_str" | "include_bytes" | "include");
    if (!include(name) && name != "concat") || node.has_error() {
        return Some(());
    }
    let Some(base) = file.parent() else { return Some(()) };
    let mut record = |args| {
        if let Some(value) = operand(args, source, deadline) {
            charge(base.as_os_str().len() + value.len() + std::mem::size_of::<PathBuf>() + 1)?;
            paths.push(base.join(value));
        }
        Some(())
    };
    let mut cursor = node.walk();
    let Some(args) = node.named_children(&mut cursor).find(|n| n.kind() == "token_tree") else {
        return Some(());
    };
    if include(name) {
        return record(args);
    }

    // In concat!(..., include_str!("..."), ...), tree-sitter exposes the
    // nested invocation as identifier, punctuation and a delimited token tree.
    let mut cursor = args.walk();
    let mut tokens = args.children(&mut cursor).filter(significant);
    let mut at_argument = false;
    while let Some(token) = tokens.next() {
        if Instant::now() >= deadline {
            return None;
        }
        if at_argument && token.kind() == "identifier" && include(&source[token.byte_range()])
            && tokens.next().is_some_and(|bang| bang.kind() == "!")
            && let Some(inner) = tokens.next().filter(|n| n.kind() == "token_tree")
        {
            record(inner)?;
        }
        at_argument = matches!(token.kind(), "(" | "[" | "{" | ",");
    }
    Some(())
}
