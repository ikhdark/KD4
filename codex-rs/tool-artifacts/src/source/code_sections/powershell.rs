//! PowerShell declarations only. Never execute, expand or resolve script text.
//! The grammar exposes names as direct children, not "name"/"body" fields.
use std::time::Instant;

use tree_sitter::Node;

#[derive(Clone, Copy)]
pub(super) struct Declaration<'a> {
    pub kind: &'static str,
    pub name: &'a str,
    pub line: usize,
    pub start: usize,
    pub start_line: usize,
    pub end: usize,
    pub header_end: usize,
    pub header_error: bool,
}

// The grammar treats a leading [Attribute()] as a separate, recovered
// type literal. Include only that unambiguous form: a bare [Type] can
// instead be an independent expression and must not be captured.
fn attribute_start<'a>(node: Node<'a>, source: &str) -> Option<Node<'a>> {
    let previous = node.prev_named_sibling()?;
    if previous.kind() != "pipeline"
        || !previous.has_error()
        || !source
            .get(previous.end_byte()..node.start_byte())?
            .trim()
            .is_empty()
    {
        return None;
    }
    let mut literal = previous;
    while literal.kind() != "type_literal" {
        if literal.named_child_count() != 1 {
            return None;
        }
        literal = literal.named_child(0)?;
    }
    let ty = literal.named_child(0)?;
    let args = literal.named_child(1)?;
    (literal.byte_range() == previous.byte_range()
        && literal.named_child_count() == 2
        && ty.kind() == "type_spec"
        && !ty.has_error()
        && args.is_error()
        && source.get(args.byte_range()) == Some("()"))
    .then_some(previous)
}

pub(super) fn declaration<'a>(
    node: Node<'_>,
    source: &'a str,
    deadline: Instant,
) -> Option<Declaration<'a>> {
    let (mut kind, field) = match node.kind() {
        "function_statement" => ("function", "function_name"),
        "class_statement" => ("class", "simple_name"),
        "class_method_definition" => ("method", "simple_name"),
        "class_property_definition" => ("property", "variable"),
        "enum_statement" => ("enum", "simple_name"),
        "enum_member" => ("member", "simple_name"),
        _ => return None,
    };
    let mut name = None;
    let mut header_end = node.end_byte();
    let mut header_error = false;
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if Instant::now() >= deadline {
            return None;
        }
        if child.kind() == "script_block" {
            // Advanced functions commonly put their parameters inside the braces.
            if let Some(params) = child.named_child(0).filter(|n| n.kind() == "param_block") {
                header_end = params.end_byte();
                header_error |= params.has_error();
            }
            break;
        }
        header_error |= child.has_error() || child.is_missing();
        match child.kind() {
            "filter" => kind = "filter",
            "workflow" => kind = "workflow",
            "{" => {
                header_end = child.start_byte();
                if node.kind() != "function_statement" {
                    break;
                }
            }
            // Only the first simple_name declares the class; later ones are bases.
            key if key == field && name.is_none() => name = Some(child),
            _ => {}
        }
    }
    let name = name.filter(|n| !n.is_missing() && !n.is_error() && !n.byte_range().is_empty())?;
    let spelling = source.get(name.byte_range())?;
    let spelling = if kind == "property" {
        spelling.strip_prefix('$')?
    } else {
        spelling
    };
    let mut start = node;
    if matches!(kind, "class" | "enum") {
        while let Some(attribute) = attribute_start(start, source) {
            if Instant::now() >= deadline {
                return None;
            }
            start = attribute;
            header_error = true;
        }
    }
    // The grammar makes the property terminator a class child. Retain an
    // explicit semicolon, but not the following newline or another member.
    let mut end = node.end_byte();
    if kind == "property"
        && let Some(terminator) = node.next_sibling()
        && terminator.kind() == ";"
        && !terminator.is_missing()
        && terminator.start_position().row == node.end_position().row
    {
        end = terminator.end_byte();
    }
    Some(Declaration {
        kind,
        name: spelling,
        line: name.start_position().row + 1,
        start: start.start_byte(),
        start_line: start.start_position().row + 1,
        end,
        header_end,
        header_error,
    })
}
