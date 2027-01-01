//! Reads Rust expressions: which places they read, write and lend out.

use tree_sitter::Node;

use super::super::Approximation;
use super::super::builder::Builder;
use super::super::jumps::Jump;
use super::super::builder::Sink;
use super::super::builder::Value;
use super::super::graph::Def;
use super::super::graph::NodeKind;
use super::super::graph::Slot;
use super::super::graph::Use;
use super::super::graph::VarId;
use super::super::graph::VarKind;
use super::super::structures;
use super::super::syntax;
use super::super::syntax::child_of_kind;
use super::super::syntax::children;
use super::super::syntax::field;
use super::super::syntax::line;
use super::block;
use super::calls;
use super::control_value;
use super::evaluate;
use super::is_control;
use super::label;
use super::macros;
use super::patterns;

fn is_constant(name: &str) -> bool {
    name.len() > 1 && name.bytes().all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        && name.bytes().any(|byte| byte.is_ascii_uppercase())
}

/// Read a variable. Changing what a `&mut` variable points at changes its target.
pub(super) fn variable(b: &Builder<'_>, var: VarId, line: u32) -> Value {
    let place = b.root(var);
    let mut value = b.read(place, line);
    if b.graph.places.vars[var as usize].reference {
        value.borrows.push(place);
    }
    value
}

pub(super) fn name<'s>(b: &mut Builder<'s>, text: &'s str, line: u32) -> Value {
    if let Some(var) = b.resolve(text) {
        return variable(b, var, line);
    }
    if is_constant(text.rsplit("::").next().unwrap_or(text)) {
        let var = b.outer(text);
        return b.read(b.root(var), line);
    }
    Value::default()
}

pub(super) fn field_of(b: &mut Builder<'_>, base: Value, name: &str, line: u32) -> Value {
    match base.place {
        Some(place) if !base.partial => {
            let (place, exact) = b.graph.places.field(place, name);
            Value { partial: !exact, ..b.read(place, line) }
        }
        _ => Value { function: None, ..base },
    }
}

/// Every named child feeds the same value.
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

pub(in super::super) fn expression<'s>(b: &mut Builder<'s>, node: Node<'_>) -> Value {
    b.nested(node, |b| read(b, node))
}

fn read<'s>(b: &mut Builder<'s>, node: Node<'_>) -> Value {
    let kind = node.kind();
    if is_control(kind) {
        return control_value(b, node);
    }
    match kind {
        "identifier" | "self" | "shorthand_field_identifier" | "scoped_identifier" => name(b, b.text(node), line(node)),
        "field_expression" => {
            let (Some(base), Some(member)) = (field(node, "value"), field(node, "field")) else { return Value::default() };
            let base = expression(b, base);
            field_of(b, base, b.text(member), line(member))
        }
        "index_expression" => {
            let parts = children(node);
            let Some((&base, rest)) = parts.split_first() else { return Value::default() };
            let mut value = expression(b, base);
            let place = value.place;
            for &index in rest {
                b.settle(&mut value, index);
                value.join(expression(b, index).read_only());
            }
            Value { place, partial: true, ..value }
        }
        "reference_expression" => {
            let Some(inner) = field(node, "value") else { return Value::default() };
            let mut value = expression(b, inner);
            if child_of_kind(node, "mutable_specifier").is_some() {
                if let Some(place) = value.place {
                    value.borrows = vec![place];
                }
            } else {
                value.borrows.clear();
            }
            value
        }
        "unary_expression" => {
            let value = joined(b, &children(node));
            if b.text(node).starts_with('*') {
                // The place survives a dereference: `*x` is what `x` points at.
                let place = value.uses.first().map(|read| read.place).filter(|_| value.uses.len() == 1);
                let named = place.filter(|&place| b.graph.places.variable(place).kind != VarKind::Temporary);
                return Value { place: named, ..value };
            }
            value.read_only()
        }
        "parenthesized_expression" | "await_expression" => {
            children(node).first().map_or_else(Value::default, |&inner| expression(b, inner))
        }
        "try_expression" => {
            let Some(&inner) = children(node).first() else { return Value::default() };
            let value = expression(b, inner);
            let mut value = b.evaluated(value);
            b.graph.error_exits.push((b.last_node(), syntax::end_line(node)));
            value.place = None;
            value
        }
        "binary_expression" => binary(b, node),
        "assignment_expression" => {
            if let (Some(left), Some(right)) = (field(node, "left"), field(node, "right")) {
                if let Some(pairs) = syntax::pairs(left, right) {
                    let values: Vec<Value> = pairs.iter().map(|&(_, element)| stored(b, element)).collect();
                    for (&(target, _), value) in pairs.iter().zip(values) {
                        assign(b, target, value, false);
                    }
                    return Value::default();
                }
                let value = expression(b, right);
                assign(b, left, value, false);
            }
            Value::default()
        }
        "compound_assignment_expr" => {
            if let (Some(left), Some(right)) = (field(node, "left"), field(node, "right")) {
                let value = expression(b, right).read_only();
                assign(b, left, value, true);
            }
            Value::default()
        }
        "call_expression" => calls::call(b, node),
        "macro_invocation" => macros::invocation(b, node),
        "closure_expression" => closure(b, node),
        "async_block" | "gen_block" => {
            let Some(body) = child_of_kind(node, "block") else { return Value::default() };
            structures::nested_function(b, true, 0, |b, _| block(b, body, Sink::Leave))
        }
        "return_expression" => {
            let value = children(node).first().map_or_else(Value::default, |&inner| expression(b, inner));
            b.leave_with(value, true);
            Value::default()
        }
        "break_expression" | "continue_expression" => {
            jump(b, node);
            Value::default()
        }
        "struct_expression" => {
            let fields = field(node, "body").map(children).unwrap_or_default();
            joined(b, &fields)
        }
        "field_initializer" => field(node, "value").map_or_else(Value::default, |value| expression(b, value)),
        "shorthand_field_initializer" | "base_field_initializer" | "arguments" | "tuple_expression" | "array_expression" => {
            joined(b, &children(node))
        }
        "type_cast_expression" => {
            field(node, "value").map_or_else(Value::default, |value| expression(b, value).read_only())
        }
        "generic_function" => field(node, "function").map_or_else(Value::default, |inner| expression(b, inner)),
        _ if kind.ends_with("_literal") || kind.ends_with("type_identifier") || kind.ends_with("_type")
            || matches!(kind, "type_arguments" | "attribute_item" | "label" | "field_identifier" | "mutable_specifier") => {
            Value::default()
        }
        _ => joined(b, &children(node)),
    }
}

/// Evaluate one element of a tuple before any target of the assignment changes.
pub(super) fn stored(b: &mut Builder<'_>, element: Node<'_>) -> Value {
    let value = expression(b, element);
    Value { place: None, ..b.step_value(value, b.lines) }
}

/// Long operator chains nest to the left, so walk them without recursion.
fn binary(b: &mut Builder<'_>, node: Node<'_>) -> Value {
    let mut operands = Vec::new();
    let mut left = node;
    while left.kind() == "binary_expression" {
        operands.extend(field(left, "right"));
        let Some(next) = field(left, "left") else { break };
        left = next;
    }
    operands.push(left);
    operands.reverse();
    joined(b, &operands).read_only()
}

fn jump<'s>(b: &mut Builder<'s>, node: Node<'_>) {
    let label = label(b, node);
    let repeats = node.kind() == "continue_expression";
    let value = children(node).into_iter().find(|child| child.kind() != "label").map(|inner| expression(b, inner));
    let Some(target) = b.breakable(label, repeats) else { return };
    if repeats {
        b.jump(Jump::Continue(target));
        return;
    }
    if let (Some(value), Some(result)) = (value, b.break_result(target)) {
        b.yield_to(result, value);
    }
    b.jump(Jump::Break(target));
}

/// Write `value` to the place that `target` names.
fn assign<'s>(b: &mut Builder<'s>, target: Node<'_>, value: Value, compound: bool) {
    let at = line(target);
    match target.kind() {
        "_" => return b.discard(value),
        "parenthesized_expression" => {
            if let Some(&inner) = children(target).first() {
                assign(b, inner, value, compound);
            }
            return;
        }
        "tuple_expression" | "array_expression" | "call_expression" | "struct_expression" | "field_initializer"
            if !(target.kind() == "call_expression" && !calls::is_constructor(b, target)) =>
        {
            let inner = match target.kind() {
                "call_expression" => field(target, "arguments").map(children),
                "struct_expression" => field(target, "body").map(children),
                "field_initializer" => field(target, "value").map(|value| vec![value]),
                _ => Some(children(target)),
            };
            for part in inner.unwrap_or_default() {
                assign(b, part, Value { place: None, ..value.clone() }, compound);
            }
            return;
        }
        _ => {}
    }
    let mut value = value;
    b.settle(&mut value, target);
    let written = expression(b, target);
    let mut defs: Vec<Def> = Vec::new();
    match written.place {
        Some(place) if !written.partial && target.kind() != "unary_expression" => {
            if b.graph.places.is_field(place) {
                b.change(place, at, &mut defs);
                defs[0].strong = !compound;
            } else {
                let var = b.graph.places.var(place);
                defs.push(b.bind(var, &value, at));
            }
        }
        Some(place) => b.change(place, at, &mut defs),
        None => {
            for &place in &written.borrows {
                b.change(place, at, &mut defs);
            }
        }
    }
    let mut uses = value.uses;
    // The index of `a[i] = v` decides what is written; the old value does not.
    uses.extend(written.uses.into_iter().filter(|read| compound || written.partial || Some(read.place) != written.place));
    let aliased = defs.len() > 1;
    if let Some(place) = written.place.filter(|_| aliased) {
        // Which value changes depends on what the written name stands for.
        let base = b.graph.places.variable(place).root;
        uses.extend(b.read(base, at).uses);
    }
    b.emit(NodeKind::Statement, uses, defs);
    if aliased {
        b.assume(Approximation::AliasesFollowedByName);
    }
}

fn closure<'s>(b: &mut Builder<'s>, node: Node<'_>) -> Value {
    let feed = b.feed.take().unwrap_or_default();
    let parameters = field(node, "parameters").map(children).unwrap_or_default();
    let Some(body) = field(node, "body") else { return Value::default() };
    structures::nested_function(b, false, parameters.len(), |b, values| {
        let outer = b.enter_header(node, field(node, "parameters").unwrap_or(node));
        for (&parameter, &var) in parameters.iter().zip(values) {
            let given = Use { place: b.root(var), line: line(parameter), slot: Slot::Operand, anytime: true };
            let mut value = Value { uses: vec![given], ..Value::default() };
            value.join(feed.clone());
            patterns::bind_parameter(b, parameter, NodeKind::Statement, &value);
        }
        b.lines = outer;
        let outer = b.enter(body);
        evaluate(b, body, Sink::Leave);
        b.lines = outer;
    })
}

/// Code after a macro that never returns.
pub(super) fn diverge(b: &mut Builder<'_>) {
    b.jump(Jump::Raise);
}
