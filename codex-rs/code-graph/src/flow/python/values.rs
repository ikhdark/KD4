//! Reads Python expressions: which places they read, write and share.

use std::collections::HashMap;

use tree_sitter::Node;

use super::super::builder::Builder;
use super::super::builder::Sink;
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
use super::calls;
use super::names;
use super::patterns;
use super::test;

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

fn field_of(b: &mut Builder<'_>, base: Value, name: &str, line: u32) -> Value {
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

pub(super) fn expression(b: &mut Builder<'_>, node: Node<'_>) -> Value {
    b.nested(node, |b| read(b, node))
}

fn read(b: &mut Builder<'_>, node: Node<'_>) -> Value {
    match node.kind() {
        "identifier" => name(b, node),
        "attribute" => {
            let (Some(base), Some(member)) = (field(node, "object"), field(node, "attribute")) else { return Value::default() };
            let base = expression(b, base);
            field_of(b, base, b.text(member), line(member))
        }
        "subscript" => {
            let parts = children(node);
            let Some((&base, indexes)) = parts.split_first() else { return Value::default() };
            let mut value = expression(b, base);
            if let [index] = indexes
                && let Some(key) = constant_key(b, *index)
            {
                return field_of(b, value, &key, line(*index));
            }
            let (place, borrows) = (value.place, value.borrows.clone());
            for &index in indexes {
                b.settle(&mut value, index);
                value.join(expression(b, index).read_only());
            }
            Value { place, borrows, partial: true, ..value }
        }
        "dictionary" => dictionary(b, node),
        "call" => calls::call(b, node, false),
        "assignment" => {
            let (Some(left), Some(right)) = (field(node, "left"), field(node, "right")) else { return Value::default() };
            let chained = node.parent().is_some_and(|parent| parent.kind() == "assignment");
            if !chained && patterns::assign_pairs(b, left, right) {
                return Value::default();
            }
            let value = expression(b, right);
            patterns::assign(b, left, value.clone(), false);
            // `a = b = value` hands the same value on.
            if chained { value } else { Value::default() }
        }
        "augmented_assignment" => {
            if let (Some(left), Some(right)) = (field(node, "left"), field(node, "right")) {
                let value = expression(b, right).read_only();
                patterns::assign(b, left, value, true);
            }
            Value::default()
        }
        "named_expression" => {
            let (Some(target), Some(value)) = (field(node, "name"), field(node, "value")) else { return Value::default() };
            let value = expression(b, value);
            patterns::assign(b, target, value, false);
            expression(b, target)
        }
        "as_pattern" => {
            let mut value = children(node).first().map_or_else(Value::default, |&inner| expression(b, inner));
            if let Some(alias) = field(node, "alias") {
                value.place = None;
                patterns::bind(b, alias, NodeKind::Statement, &value);
                return Value::default();
            }
            value
        }
        "binary_operator" | "boolean_operator" | "comparison_operator" => operators(b, node),
        "not_operator" | "unary_operator" => joined(b, &children(node)).read_only(),
        "conditional_expression" => conditional(b, node),
        "lambda" => nested_function(b, node),
        "list_comprehension" | "set_comprehension" | "dictionary_comprehension" | "generator_expression" => comprehension(b, node),
        "yield" => {
            let value = joined(b, &children(node));
            b.leave_with(value.clone(), false);
            value
        }
        "string" | "concatenated_string" => {
            let mut all = Value::default();
            for part in children(node) {
                match part.kind() {
                    "interpolation" | "string" => all.join(expression(b, part)),
                    _ => {}
                }
            }
            all.read_only()
        }
        "await" | "parenthesized_expression" | "decorator" => {
            children(node).first().map_or_else(Value::default, |&inner| expression(b, inner))
        }
        "keyword_argument" => field(node, "value").map_or_else(Value::default, |value| expression(b, value)),
        "integer" | "float" | "true" | "false" | "none" | "ellipsis" | "string_content" | "type" | "type_conversion" | "pass_statement" => {
            Value::default()
        }
        _ => joined(b, &children(node)),
    }
}

/// `d["key"]` and `{"key": value}` name one field of the dictionary.
fn constant_key(b: &Builder<'_>, node: Node<'_>) -> Option<String> {
    if node.kind() != "string" || children(node).iter().any(|part| part.kind() == "interpolation") {
        return None;
    }
    let text = b.text(node).trim_matches(['"', '\'']);
    Some(format!("[\"{text}\"]"))
}

/// A new dictionary shares only the values that its own keys hold.
fn dictionary(b: &mut Builder<'_>, node: Node<'_>) -> Value {
    let mut all = Value::default();
    let mut members = Vec::new();
    for part in children(node) {
        b.settle(&mut all, part);
        let value = expression(b, part);
        let value = b.part(value, part);
        if let Some(key) = field(part, "key").and_then(|key| constant_key(b, key)) {
            members.extend(value.borrows.iter().map(|&place| (Box::from(key.as_str()), place)));
        }
        all.join(value);
    }
    Value { members, ..all.read_only() }
}

/// Long operator chains nest to the left, so walk them without recursion.
fn operators(b: &mut Builder<'_>, node: Node<'_>) -> Value {
    let mut operands = Vec::new();
    let mut left = node;
    let chooses = node.kind() == "boolean_operator";
    while matches!(left.kind(), "binary_operator" | "boolean_operator") {
        operands.extend(field(left, "right"));
        let Some(next) = field(left, "left") else { break };
        left = next;
    }
    if left.kind() == "comparison_operator" {
        operands.extend(children(left).into_iter().rev());
    } else {
        operands.push(left);
    }
    operands.reverse();
    let value = joined(b, &operands);
    // `a or b` is one of its operands; arithmetic builds a new value.
    if chooses { Value { function: None, ..value } } else { value.read_only() }
}

fn conditional(b: &mut Builder<'_>, node: Node<'_>) -> Value {
    let result = b.temporary();
    let mut ends = Vec::new();
    let mut next = Some(node);
    while let Some(node) = next.take() {
        let [yes, condition, no] = children(node)[..] else { break };
        let failed = test(b, condition, condition);
        let outer = b.enter(yes);
        let value = expression(b, yes);
        b.consume(Sink::Store(result), value);
        b.lines = outer;
        ends.append(&mut b.current);
        b.current = failed;
        if no.kind() == "conditional_expression" {
            next = Some(no);
        } else {
            let outer = b.enter(no);
            let value = expression(b, no);
            b.consume(Sink::Store(result), value);
            b.lines = outer;
        }
    }
    b.current.extend(ends);
    b.result(result)
}

fn comprehension(b: &mut Builder<'_>, node: Node<'_>) -> Value {
    let Some(body) = field(node, "body") else { return Value::default() };
    let result = b.temporary();
    let mut skipped = Vec::new();
    b.scopes.push(HashMap::new());
    for clause in children(node) {
        let outer = b.enter(clause);
        match clause.kind() {
            "for_in_clause" => {
                if let (Some(left), Some(right)) = (field(clause, "left"), field(clause, "right")) {
                    let items = expression(b, right);
                    let items = Value { place: None, function: None, ..items };
                    names::declare_target(b, left);
                    patterns::bind(b, left, NodeKind::Statement, &items);
                }
            }
            "if_clause" => {
                if let Some(&condition) = children(clause).first() {
                    skipped.extend(test(b, clause, condition));
                }
            }
            _ => {}
        }
        b.lines = outer;
    }
    let outer = b.enter(body);
    let value = match body.kind() {
        "pair" => joined(b, &children(body)),
        _ => expression(b, body),
    };
    b.yield_to(result, value);
    b.lines = outer;
    b.scopes.pop();
    b.current.extend(skipped);
    b.result(result).read_only()
}

/// A lambda or a `def` inside the analysed function, analysed where it is written.
pub(super) fn nested_function(b: &mut Builder<'_>, node: Node<'_>) -> Value {
    let feed = b.feed.take().unwrap_or_default();
    let Some(body) = field(node, "body") else { return Value::default() };
    let parameters: Vec<Node<'_>> = field(node, "parameters").map(children).unwrap_or_default().into_iter()
        .filter(|parameter| !matches!(parameter.kind(), "keyword_separator" | "positional_separator")).collect();
    structures::nested_function(b, false, parameters.len(), |b, values| {
        let outer = b.enter_header(node, field(node, "parameters").unwrap_or(node));
        if node.kind() != "lambda" {
            names::declare_locals(b, body);
        }
        for (&parameter, &var) in parameters.iter().zip(values) {
            let given = Use { place: b.root(var), line: line(parameter), slot: Slot::Operand, anytime: true };
            let mut value = Value { uses: vec![given], ..Value::default() };
            value.join(feed.clone());
            names::declare_parameter(b, parameter, VarKind::Local);
            patterns::bind_parameter(b, parameter, NodeKind::Statement, &value);
        }
        b.lines = outer;
        if node.kind() == "lambda" {
            let outer = b.enter(body);
            let value = expression(b, body);
            b.leave_with(value, false);
            b.lines = outer;
        } else {
            block(b, body);
        }
    })
}
