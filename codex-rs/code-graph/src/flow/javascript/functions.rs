//! Reads JavaScript functions and classes that are written inside the analysed function.

use tree_sitter::Node;

use super::super::builder::Builder;
use super::super::builder::Value;
use super::super::graph::NodeKind;
use super::super::graph::Slot;
use super::super::graph::Use;
use super::super::graph::VarKind;
use super::super::structures;
use super::super::syntax::children;
use super::super::syntax::field;
use super::super::syntax::line;
use super::block;
use super::names;
use super::patterns;
use super::ternary;
use super::values;

pub(super) fn is_function(kind: &str) -> bool {
    matches!(kind, "arrow_function" | "function_expression" | "generator_function")
}

/// Give `this` its value: the object the function was called on.
pub(super) fn bind_this(b: &mut Builder<'_>, kind: NodeKind, line: u32) {
    if let Some(var) = b.resolve("this") {
        let def = b.bind(var, &Value::default(), line);
        b.emit(kind, Vec::new(), vec![def]);
    }
}

/// A function body, or the expression that an arrow function returns.
pub(super) fn body(b: &mut Builder<'_>, node: Node<'_>) {
    if node.kind() == "statement_block" {
        block(b, &children(node));
        return;
    }
    let outer = b.enter(node);
    let mut inner = node;
    while inner.kind() == "parenthesized_expression"
        && let Some(&next) = children(inner).first()
    {
        inner = next;
    }
    if inner.kind() == "ternary_expression" {
        ternary(b, inner, super::super::builder::Sink::Leave);
    } else {
        let value = values::expression(b, inner);
        b.leave_with(value, false);
    }
    b.lines = outer;
}

/// An inner function, analysed where it is written.
pub(super) fn nested(b: &mut Builder<'_>, node: Node<'_>) -> Value {
    let feed = b.feed.take().unwrap_or_default();
    let Some(inner) = field(node, "body") else { return Value::default() };
    let parameters = match field(node, "parameter") {
        Some(only) => vec![only],
        None => field(node, "parameters").map(children).unwrap_or_default(),
    };
    structures::nested_function(b, false, parameters.len(), |b, values| {
        let outer = b.enter_header(node, field(node, "parameters").or_else(|| field(node, "parameter")).unwrap_or(node));
        if node.kind() != "arrow_function" {
            b.declare("this", VarKind::Local);
        }
        names::hoist_vars(b, inner);
        for (&parameter, &var) in parameters.iter().zip(values) {
            let given = Use { place: b.root(var), line: line(parameter), slot: Slot::Operand, anytime: true };
            let mut value = Value { uses: vec![given], ..Value::default() };
            value.join(feed.clone());
            names::declare(b, parameter, VarKind::Local);
            patterns::bind(b, parameter, NodeKind::Statement, &value);
        }
        b.lines = outer;
        body(b, inner);
    })
}

/// `function name() {}` exists before the block's other statements run.
pub(super) fn declaration(b: &mut Builder<'_>, node: Node<'_>) {
    let outer = b.enter(node);
    let value = b.nested(node, |b| nested(b, node));
    if let Some(name) = field(node, "name")
        && let Some(var) = b.resolve(b.text(name))
    {
        let def = b.bind(var, &value, line(name));
        b.emit(NodeKind::Statement, value.uses, vec![def]);
    }
    b.lines = outer;
}

/// Everything that a class written here can read of the function around it.
pub(super) fn class(b: &mut Builder<'_>, node: Node<'_>) -> Value {
    let mut all = Value::default();
    for part in children(node) {
        match part.kind() {
            "class_heritage" => all.join(values::expression(b, part)),
            "class_body" => {
                for member in children(part) {
                    let value = match member.kind() {
                        "method_definition" => b.nested(member, |b| nested(b, member)),
                        "field_definition" | "public_field_definition" => {
                            field(member, "value").map_or_else(Value::default, |value| values::expression(b, value))
                        }
                        _ => Value::default(),
                    };
                    all.join(value);
                }
            }
            _ => {}
        }
    }
    Value { function: None, ..all }.read_only()
}
