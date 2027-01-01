//! Reads JavaScript and TypeScript expressions: which places they read, write and share.

use tree_sitter::Node;

use super::super::builder::Builder;
use super::super::builder::Sink;
use super::super::builder::Value;
use super::super::syntax::children;
use super::super::syntax::field;
use super::super::syntax::line;
use super::calls;
use super::functions;
use super::names;
use super::patterns;
use super::ternary;

/// Read a name. Objects are shared, so changing the value changes what the name holds.
pub(super) fn name(b: &mut Builder<'_>, node: Node<'_>) -> Value {
    let text = b.text(node);
    let var = match b.resolve(text) {
        Some(var) => var,
        None if names::is_definition(b, text) => return Value::default(),
        None => b.outer(text),
    };
    let place = b.root(var);
    let mut value = b.read(place, line(node));
    value.borrows.push(place);
    value
}

pub(super) fn field_of(b: &mut Builder<'_>, base: Value, name: &str, line: u32) -> Value {
    match base.place {
        Some(place) if !base.partial => {
            let (place, exact) = b.graph.places.field(place, name);
            Value { partial: !exact, borrows: vec![place], ..b.read(place, line) }
        }
        _ => Value { function: None, ..base },
    }
}

/// Every node feeds the same value.
fn joined(b: &mut Builder<'_>, nodes: &[Node<'_>]) -> Value {
    let mut all = Value::default();
    for &node in nodes {
        b.settle(&mut all, node);
        let value = expression(b, node);
        let value = b.part(value, node);
        all.join(value);
    }
    all
}

fn first(b: &mut Builder<'_>, node: Node<'_>) -> Value {
    children(node).first().map_or_else(Value::default, |&inner| expression(b, inner))
}

pub(super) fn expression<'s>(b: &mut Builder<'s>, node: Node<'_>) -> Value {
    b.nested(node, |b| read(b, node))
}

fn read(b: &mut Builder<'_>, node: Node<'_>) -> Value {
    let kind = node.kind();
    match kind {
        "identifier" | "this" | "shorthand_property_identifier" => name(b, node),
        "member_expression" => {
            let (Some(base), Some(member)) = (field(node, "object"), field(node, "property")) else { return Value::default() };
            let base = expression(b, base);
            field_of(b, base, b.text(member), line(member))
        }
        "subscript_expression" => {
            let (Some(base), Some(index)) = (field(node, "object"), field(node, "index")) else { return Value::default() };
            let mut value = expression(b, base);
            if index.kind() == "string" {
                let key = b.text(index).trim_matches(['"', '\'']);
                return field_of(b, value, key, line(index));
            }
            let (place, borrows) = (value.place, value.borrows.clone());
            b.settle(&mut value, index);
            value.join(expression(b, index).read_only());
            Value { place, borrows, partial: true, ..value }
        }
        "call_expression" | "new_expression" => calls::call(b, node, false),
        "assignment_expression" | "augmented_assignment_expression" => {
            let (Some(left), Some(right)) = (field(node, "left"), field(node, "right")) else { return Value::default() };
            if patterns::assign_pairs(b, left, right) {
                return result_of(b, node, left);
            }
            let value = expression(b, right);
            patterns::assign(b, left, value, kind == "augmented_assignment_expression");
            result_of(b, node, left)
        }
        "update_expression" => {
            let Some(target) = field(node, "argument") else { return Value::default() };
            patterns::assign(b, target, Value::default(), true);
            result_of(b, node, target)
        }
        "unary_expression" => {
            let Some(target) = field(node, "argument") else { return Value::default() };
            if b.text(node).starts_with("delete") {
                patterns::assign(b, target, Value::default(), true);
                return Value::default();
            }
            expression(b, target).read_only()
        }
        "binary_expression" => binary(b, node),
        "ternary_expression" => {
            let result = b.temporary();
            ternary(b, node, Sink::Store(result));
            b.result(result)
        }
        "arrow_function" | "function_expression" | "generator_function" | "method_definition" => functions::nested(b, node),
        "class" => functions::class(b, node),
        "yield_expression" => {
            let value = first(b, node);
            b.leave_with(value.clone(), false);
            value
        }
        "sequence_expression" => {
            let parts = children(node);
            let mut last = Value::default();
            for part in parts {
                b.discard(last);
                last = expression(b, part);
            }
            last
        }
        "await_expression" | "parenthesized_expression" | "as_expression" | "satisfies_expression" | "non_null_expression" => first(b, node),
        "type_assertion" => children(node).last().map_or_else(Value::default, |&inner| expression(b, inner)),
        "object" => object(b, node),
        "array" => {
            let value = joined(b, &children(node));
            Value { function: None, ..value }
        }
        "pair" => {
            let key = field(node, "key").filter(|key| key.kind() == "computed_property_name");
            let mut value = key.map_or_else(Value::default, |key| expression(b, key).read_only());
            if let Some(inner) = field(node, "value") {
                b.settle(&mut value, inner);
                value.join(expression(b, inner));
            }
            value
        }
        "template_string" => calls::template(b, node),
        "jsx_opening_element" | "jsx_self_closing_element" => {
            // The component's name is fixed; its attributes carry values.
            let name = field(node, "name");
            let attributes: Vec<Node<'_>> = children(node).into_iter().filter(|child| Some(*child) != name).collect();
            joined(b, &attributes)
        }
        "jsx_closing_element" | "property_identifier" | "private_property_identifier" | "string" | "number" | "regex" | "super" | "import"
        | "type_annotation" | "type_arguments" | "type_identifier" | "predefined_type" | "null" | "true" | "false" | "undefined"
        | "jsx_text" | "meta_property" | "statement_identifier" => Value::default(),
        _ if kind.ends_with("_type") => Value::default(),
        _ => joined(b, &children(node)),
    }
}

/// A new object shares only the values that its own fields hold.
fn object(b: &mut Builder<'_>, node: Node<'_>) -> Value {
    let mut all = Value::default();
    let mut members = Vec::new();
    for part in children(node) {
        b.settle(&mut all, part);
        let value = expression(b, part);
        let value = b.part(value, part);
        let name = match part.kind() {
            "shorthand_property_identifier" => Some(part),
            "pair" => field(part, "key").filter(|key| key.kind() == "property_identifier"),
            _ => None,
        };
        if let Some(name) = name {
            members.extend(value.borrows.iter().map(|&place| (Box::from(b.text(name)), place)));
        }
        all.join(value);
    }
    Value { members, ..all.read_only() }
}

/// The value of an assignment that something else uses.
fn result_of(b: &mut Builder<'_>, node: Node<'_>, target: Node<'_>) -> Value {
    let unused = node.parent().is_none_or(|parent| {
        parent.kind() == "expression_statement"
            || parent.kind() == "for_statement" && field(parent, "condition") != Some(node)
    });
    if unused || !matches!(target.kind(), "identifier" | "member_expression") { Value::default() } else { expression(b, target) }
}

/// Long operator chains nest to the left, so walk them without recursion.
fn binary(b: &mut Builder<'_>, node: Node<'_>) -> Value {
    let mut operands = Vec::new();
    let mut left = node;
    let mut chooses = false;
    while left.kind() == "binary_expression" {
        operands.extend(field(left, "right"));
        chooses |= field(left, "operator").is_some_and(|operator| matches!(operator.kind(), "||" | "&&" | "??"));
        let Some(next) = field(left, "left") else { break };
        left = next;
    }
    operands.push(left);
    operands.reverse();
    let value = joined(b, &operands);
    // `a || b` is one of its operands; arithmetic builds a new value.
    if chooses { Value { function: None, ..value } } else { value.read_only() }
}
