//! Reads JavaScript and TypeScript statements and control flow into the flow graph.

use std::collections::HashMap;

use tree_sitter::Node;

use super::builder::Builder;
use super::jumps::Jump;
use super::jumps::Path;
use super::builder::Sink;
use super::builder::Value;
use super::graph::NodeKind;
use super::graph::VarKind;
use super::locate::Function;
use super::structures;
use super::structures::Choice;
use super::structures::Loop;
use super::syntax::children;
use super::syntax::field;
use super::syntax::line;

mod calls;
mod functions;
mod names;
mod patterns;
mod values;

use values::expression;

pub(super) fn function<'s>(b: &mut Builder<'s>, function: &Function<'_>, root: Node<'_>) {
    names::collect_definitions(b, root);
    if function.owns_this {
        b.declare("this", VarKind::Parameter);
        functions::bind_this(b, NodeKind::Parameter(None), line(function.node));
    }
    let Some(body) = field(function.node, "body") else { return };
    names::hoist_vars(b, body);
    for &(index, parameter) in &function.parameters {
        let outer = b.enter(parameter);
        names::declare(b, parameter, VarKind::Parameter);
        patterns::bind(b, parameter, NodeKind::Parameter(index), &Value::default());
        b.lines = outer;
    }
    functions::body(b, body);
}

/// Statements of a block, with everything they declare known from the start.
pub(super) fn block<'s>(b: &mut Builder<'s>, statements: &[Node<'_>]) {
    for &node in statements {
        names::declare_statement(b, node);
    }
    for &node in statements {
        let inner = if node.kind() == "export_statement" { field(node, "declaration").unwrap_or(node) } else { node };
        if matches!(inner.kind(), "function_declaration" | "generator_function_declaration") {
            functions::declaration(b, inner);
        }
    }
    for &node in statements {
        if b.stopped() {
            return;
        }
        let outer = b.enter(node);
        statement(b, node, None);
        b.lines = outer;
    }
}

/// A single statement in its own scope, such as the body of an `if`.
fn scoped<'s>(b: &mut Builder<'s>, node: Node<'_>) {
    b.nested(node, |b| {
        b.scopes.push(HashMap::new());
        if node.kind() == "statement_block" {
            block(b, &children(node));
        } else {
            let outer = b.enter(node);
            statement(b, node, None);
            b.lines = outer;
        }
        b.scopes.pop();
        Value::default()
    });
}

fn first(node: Node<'_>) -> Option<Node<'_>> {
    children(node).first().copied()
}

/// `label` names the statement when a labelled statement holds it.
fn statement<'s>(b: &mut Builder<'s>, node: Node<'_>, label: Option<&'s str>) {
    let lines = b.lines;
    match node.kind() {
        "expression_statement" => {
            if let Some(inner) = first(node) {
                effect(b, inner);
            }
        }
        "lexical_declaration" | "variable_declaration" => {
            let declarators = children(node);
            // Each of several declarations is a statement of its own.
            b.lines.split |= declarators.len() > 1;
            for declarator in declarators {
                let outer = b.enter(declarator);
                declaration(b, declarator);
                b.lines = outer;
            }
        }
        "statement_block" => scoped(b, node),
        "if_statement" => if_statement(b, node),
        "while_statement" | "do_statement" | "for_statement" | "for_in_statement" => loop_statement(b, node, label),
        "switch_statement" => switch(b, node, label),
        "try_statement" => try_statement(b, node),
        "return_statement" => {
            let value = first(node).map_or_else(Value::default, |value| expression(b, value));
            b.leave_with(value, true);
        }
        "throw_statement" => {
            let value = first(node).map_or_else(Value::default, |value| expression(b, value));
            b.throw(value);
        }
        "break_statement" | "continue_statement" => {
            let label = field(node, "label").map(|label| b.text(label));
            let repeats = node.kind() == "continue_statement";
            if let Some(target) = b.breakable(label, repeats) {
                b.jump(if repeats { Jump::Continue(target) } else { Jump::Break(target) });
            }
        }
        "labeled_statement" => {
            let Some(body) = field(node, "body") else { return };
            let label = field(node, "label").map(|label| b.text(label));
            if matches!(body.kind(), "while_statement" | "do_statement" | "for_statement" | "for_in_statement" | "switch_statement") {
                statement(b, body, label);
            } else {
                structures::breakable(b, label, false, None, |b| scoped(b, body));
            }
        }
        "class_declaration" | "abstract_class_declaration" => {
            let value = functions::class(b, node);
            if let Some(name) = field(node, "name")
                && let Some(var) = b.resolve(b.text(name))
            {
                let def = b.bind(var, &value, line(name));
                b.emit(NodeKind::Statement, value.uses, vec![def]);
            }
        }
        "export_statement" => {
            if let Some(inner) = field(node, "declaration").or_else(|| field(node, "value")) {
                statement(b, inner, None);
            }
        }
        // Hoisted, types or nothing to run.
        "function_declaration" | "generator_function_declaration" | "function_signature" | "empty_statement" | "debugger_statement"
        | "import_statement" | "interface_declaration" | "type_alias_declaration" | "enum_declaration" | "ambient_declaration"
        | "internal_module" | "module" => {}
        _ => {
            let value = expression(b, node);
            b.discard(value);
        }
    }
    b.lines = lines;
}

/// An expression evaluated only for what it does.
fn effect(b: &mut Builder<'_>, node: Node<'_>) {
    let mut call = node;
    while matches!(call.kind(), "await_expression" | "parenthesized_expression")
        && let Some(inner) = first(call)
    {
        call = inner;
    }
    let value = match call.kind() {
        "call_expression" => b.nested(call, |b| calls::call(b, call, true)),
        _ => expression(b, node),
    };
    b.discard(value);
}

fn declaration(b: &mut Builder<'_>, node: Node<'_>) {
    let (Some(name), Some(value)) = (field(node, "name"), field(node, "value")) else { return };
    if patterns::assign_pairs(b, name, value) {
        return;
    }
    let value = expression(b, value);
    patterns::bind(b, name, NodeKind::Statement, &value);
}

fn test(b: &mut Builder<'_>, start: Node<'_>, condition: Node<'_>) -> Vec<Path> {
    let outer = b.enter_header(start, condition);
    let value = expression(b, condition);
    let failed = structures::test(b, value.uses);
    b.lines = outer;
    failed
}

fn if_statement(b: &mut Builder<'_>, node: Node<'_>) {
    let mut ends = Vec::new();
    let mut next = Some(node);
    while let Some(node) = next.take() {
        let (Some(condition), Some(consequence)) = (field(node, "condition"), field(node, "consequence")) else { break };
        let failed = test(b, node, condition);
        scoped(b, consequence);
        ends.append(&mut b.current);
        b.current = failed;
        let Some(alternative) = field(node, "alternative").and_then(first) else { break };
        if alternative.kind() == "if_statement" {
            next = Some(alternative);
        } else {
            scoped(b, alternative);
        }
    }
    b.current.extend(ends);
}

/// `a ? b : c`, whose value goes to `sink`.
pub(super) fn ternary(b: &mut Builder<'_>, node: Node<'_>, sink: Sink) {
    let mut ends = Vec::new();
    let mut next = Some(node);
    while let Some(node) = next.take() {
        let (Some(condition), Some(yes), Some(no)) =
            (field(node, "condition"), field(node, "consequence"), field(node, "alternative"))
        else {
            break;
        };
        let failed = test(b, condition, condition);
        let outer = b.enter(yes);
        let value = expression(b, yes);
        b.consume(sink, value);
        b.lines = outer;
        ends.append(&mut b.current);
        b.current = failed;
        if no.kind() == "ternary_expression" {
            next = Some(no);
        } else {
            let outer = b.enter(no);
            let value = expression(b, no);
            b.consume(sink, value);
            b.lines = outer;
        }
    }
    b.current.extend(ends);
}

fn loop_statement<'s>(b: &mut Builder<'s>, node: Node<'_>, label: Option<&'s str>) {
    let Some(body) = field(node, "body") else { return };
    let shape = Loop { label, result: None, tests_last: node.kind() == "do_statement" };
    b.scopes.push(HashMap::new());
    match node.kind() {
        "for_statement" => {
            if let Some(initial) = field(node, "initializer") {
                let outer = b.enter(initial);
                names::declare_statement(b, initial);
                match initial.kind() {
                    "lexical_declaration" | "variable_declaration" | "expression_statement" => statement(b, initial, None),
                    "empty_statement" => {}
                    _ => effect(b, initial),
                }
                b.lines = outer;
            }
            let condition = field(node, "condition").filter(|condition| condition.kind() != "empty_statement");
            structures::repeat(
                b, &shape,
                |b| match condition {
                    Some(condition) => test(b, node, condition),
                    None => structures::endless(b),
                },
                |b| scoped(b, body),
                |b| {
                    if let Some(increment) = field(node, "increment") {
                        let outer = b.enter(increment);
                        effect(b, increment);
                        b.lines = outer;
                    }
                },
                |_| {},
            );
        }
        "for_in_statement" => {
            if let (Some(left), Some(right)) = (field(node, "left"), field(node, "right")) {
                let outer = b.enter_header(node, right);
                let items = expression(b, right);
                if field(node, "kind").is_some() {
                    names::declare(b, left, VarKind::Local);
                }
                let items = Value { place: None, function: None, ..items };
                structures::repeat(
                    b, &shape,
                    |b| {
                        let failed = structures::test(b, items.uses.clone());
                        patterns::bind(b, left, NodeKind::Statement, &items);
                        b.lines = outer;
                        failed
                    },
                    |b| scoped(b, body), |_| {}, |_| {},
                );
            }
        }
        _ => {
            if let Some(condition) = field(node, "condition") {
                let start = if shape.tests_last { condition } else { node };
                structures::repeat(b, &shape, |b| test(b, start, condition), |b| scoped(b, body), |_| {}, |_| {});
            }
        }
    }
    b.scopes.pop();
}

fn switch<'s>(b: &mut Builder<'s>, node: Node<'_>, label: Option<&'s str>) {
    let (Some(value), Some(body)) = (field(node, "value"), field(node, "body")) else { return };
    let outer = b.enter_header(node, value);
    let value = expression(b, value);
    let cases = children(body);
    let tests: Vec<Value> = cases.iter()
        .map(|&case| field(case, "value").map_or_else(Value::default, |value| expression(b, value)))
        .collect();
    b.scopes.push(HashMap::new());
    let bodies: Vec<Vec<Node<'_>>> = cases.iter().map(|&case| {
        let tested = field(case, "value");
        children(case).into_iter().filter(|child| Some(*child) != tested).collect()
    }).collect();
    for &node in bodies.iter().flatten() {
        names::declare_statement(b, node);
    }
    structures::breakable(b, label, true, None, |b| {
        let mut choice = Choice::new(b, value.uses.clone());
        b.lines = outer;
        let mut fallen: Vec<Path> = Vec::new();
        for ((&case, test), body) in cases.iter().zip(tests).zip(&bodies) {
            let outer = b.enter_header(case, field(case, "value").unwrap_or(case));
            let mut uses = value.uses.clone();
            uses.extend(test.uses);
            choice.arm(b, uses);
            b.lines = outer;
            b.current.append(&mut fallen);
            for &node in body {
                let outer = b.enter(node);
                if matches!(node.kind(), "function_declaration" | "generator_function_declaration") {
                    functions::declaration(b, node);
                }
                statement(b, node, None);
                b.lines = outer;
            }
            fallen = std::mem::take(&mut b.current);
        }
        b.current = fallen;
        choice.end_arm(b);
        choice.finish(b, cases.iter().any(|case| case.kind() == "switch_default"));
    });
    b.scopes.pop();
}

fn try_statement(b: &mut Builder<'_>, node: Node<'_>) {
    let Some(body) = field(node, "body") else { return };
    let handled = |b: &mut Builder<'_>| {
        let Some(handler) = field(node, "handler") else { return scoped(b, body) };
        let guarded = structures::guarded(b, |b| scoped(b, body));
        let mut ends = std::mem::take(&mut b.current);
        let parameter = field(handler, "parameter");
        b.scopes.push(HashMap::new());
        let outer = b.enter_header(handler, parameter.unwrap_or(handler));
        let caught = guarded.handler(b);
        if let Some(parameter) = parameter {
            names::declare(b, parameter, VarKind::Local);
            patterns::bind(b, parameter, NodeKind::Statement, &caught);
        }
        b.lines = outer;
        if let Some(body) = field(handler, "body") {
            scoped(b, body);
        }
        b.scopes.pop();
        b.current.append(&mut ends);
    };
    match field(node, "finalizer").and_then(|last| field(last, "body")) {
        Some(last) => structures::with_finally(b, handled, |b| scoped(b, last)),
        None => handled(b),
    }
}
