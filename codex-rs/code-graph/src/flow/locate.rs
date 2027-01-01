//! Finds the function to analyse, its name and its parameters.

use codex_tool_artifacts::source::code_sections::SourceKind;
use tree_sitter::Node;

use super::FlowError;
use super::Request;
use super::Seed;
use super::syntax;
use super::syntax::child_of_kind;
use super::syntax::children;
use super::syntax::field;
use super::syntax::text;

const ANONYMOUS: &str = "(anonymous)";

pub(super) struct Function<'t> {
    pub node: Node<'t>,
    pub name: Box<str>,
    pub start_line: u32,
    pub end_line: u32,
    /// With the index that callers count, which leaves out a receiver.
    pub parameters: Vec<(Option<u16>, Node<'t>)>,
    /// JavaScript: `this` is the function's own, not captured.
    pub owns_this: bool,
}

fn is_callable(node: Node<'_>, language: SourceKind) -> bool {
    let kind = node.kind();
    let callable = match language {
        SourceKind::Rust => kind == "function_item",
        SourceKind::Python => kind == "function_definition",
        _ => matches!(
            kind,
            "function_declaration" | "generator_function_declaration" | "function_expression" | "generator_function"
                | "arrow_function" | "method_definition"
        ),
    };
    callable && field(node, "body").is_some()
}

pub(super) fn function<'t>(request: &Request<'t>) -> Result<Function<'t>, FlowError> {
    let node = match &request.function {
        Some(range) => in_range(request, range.start, range.end)
            .ok_or(FlowError::NoFunctionInRange { start_byte: range.start, end_byte: range.end })?,
        None => {
            let line = match request.seed {
                Seed::Line { line, .. } | Seed::Argument { line, .. } | Seed::CallResult { line, .. } => line,
                Seed::Return | Seed::Parameter { .. } => return Err(FlowError::FunctionNotGiven),
            };
            around_line(request, line).ok_or(FlowError::NoFunctionAtLine { line })?
        }
    };
    Ok(Function {
        node,
        name: name(node, request.source),
        start_line: syntax::line(node),
        end_line: syntax::end_line(node),
        parameters: parameters(node, request),
        owns_this: node.kind() == "method_definition"
            || node.parent().is_some_and(|parent| matches!(parent.kind(), "field_definition" | "public_field_definition")),
    })
}

/// The range may also hold attributes, decorators or the declaration around the function.
fn in_range<'t>(request: &Request<'t>, start: usize, end: usize) -> Option<Node<'t>> {
    let around = request.root.descendant_for_byte_range(start, end.max(start + 1) - 1)?;
    let mut level = vec![around];
    for _ in 0..6 {
        let found = level.iter().copied().find(|&node| {
            is_callable(node, request.language) && node.start_byte() < end && node.end_byte() > start
        });
        if found.is_some() {
            return found;
        }
        level = level.into_iter().flat_map(children).collect();
    }
    std::iter::successors(Some(around), Node::parent).find(|&node| is_callable(node, request.language))
}

fn around_line<'t>(request: &Request<'t>, line: u32) -> Option<Node<'t>> {
    let row = line.checked_sub(1)? as usize;
    let mut named = None;
    let mut with_block = None;
    let mut outermost = None;
    let mut level = vec![request.root];
    // Every level holds only nodes that span the row, so this follows a few paths down.
    while !level.is_empty() {
        let mut next = Vec::new();
        for node in level {
            if is_callable(node, request.language) {
                outermost.get_or_insert(node);
                if is_named(node) {
                    named = Some(node);
                } else if field(node, "body").is_some_and(|body| body.kind() == "statement_block") {
                    with_block = Some(node);
                }
            }
            let mut cursor = node.walk();
            next.extend(node.named_children(&mut cursor).filter(|child| {
                child.start_position().row <= row && child.end_position().row >= row
            }));
        }
        level = next;
    }
    named.or(with_block).or(outermost)
}

/// A function that other code can name, unlike a callback.
fn is_named(node: Node<'_>) -> bool {
    field(node, "name").is_some() || naming_parent(node).is_some()
}

/// The declaration, property or assignment that gives an anonymous function its name.
fn naming_parent(node: Node<'_>) -> Option<Node<'_>> {
    let parent = node.parent()?;
    match parent.kind() {
        "variable_declarator" => field(parent, "name"),
        "pair" => field(parent, "key"),
        "assignment_expression" => field(parent, "left"),
        "field_definition" => field(parent, "property"),
        "public_field_definition" => field(parent, "name"),
        _ => None,
    }
}

fn name(node: Node<'_>, source: &str) -> Box<str> {
    match field(node, "name").or_else(|| naming_parent(node)) {
        Some(name) => crate::facts::one_line(text(name, source), super::STEP_TEXT_BYTES),
        None => ANONYMOUS.into(),
    }
}

fn parameters<'t>(node: Node<'t>, request: &Request<'t>) -> Vec<(Option<u16>, Node<'t>)> {
    // `x => ..` has one parameter without a list.
    if let Some(only) = field(node, "parameter") {
        return vec![(Some(0), only)];
    }
    let Some(list) = field(node, "parameters") else { return Vec::new() };
    let mut receiver = request.language == SourceKind::Python && is_python_method(node, request.source);
    let mut found = Vec::new();
    let mut index = 0;
    for parameter in children(list) {
        match parameter.kind() {
            "self_parameter" => found.push((None, parameter)),
            "attribute_item" | "keyword_separator" | "positional_separator" | "variadic_parameter" | "decorator" => {}
            "required_parameter" if child_of_kind(parameter, "this").is_some() => {}
            _ if receiver => {
                receiver = false;
                found.push((None, parameter));
            }
            _ => {
                found.push((Some(index), parameter));
                index += 1;
            }
        }
    }
    found
}

/// Defined in a class body, so the first parameter is the object or the class.
fn is_python_method(node: Node<'_>, source: &str) -> bool {
    let Some(mut parent) = node.parent() else { return false };
    if parent.kind() == "decorated_definition" {
        let is_static = children(parent).iter()
            .any(|child| child.kind() == "decorator" && text(*child, source).trim_start_matches('@').trim() == "staticmethod");
        if is_static {
            return false;
        }
        let Some(outer) = parent.parent() else { return false };
        parent = outer;
    }
    parent.parent().is_some_and(|class| class.kind() == "class_definition")
}
