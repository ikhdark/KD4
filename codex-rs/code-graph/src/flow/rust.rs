//! Reads Rust statements and control flow into the flow graph.

use std::collections::HashMap;

use tree_sitter::Node;

use super::builder::Builder;
use super::jumps::Path;
use super::builder::Sink;
use super::builder::Value;
use super::graph::NodeKind;
use super::graph::VarId;
use super::graph::VarKind;
use super::locate::Function;
use super::structures;
use super::structures::Choice;
use super::structures::Loop;
use super::syntax::child_of_kind;
use super::syntax::children;
use super::syntax::field;
use super::syntax::line;
use super::syntax::pairs;

mod calls;
mod macros;
mod patterns;
mod values;

use patterns::bind_pattern;
use values::expression;

pub(super) fn function(b: &mut Builder<'_>, function: &Function<'_>) {
    let Some(body) = field(function.node, "body") else { return };
    for &(index, parameter) in &function.parameters {
        let outer = b.enter(parameter);
        patterns::bind_parameter(b, parameter, NodeKind::Parameter(index), &Value::default());
        b.lines = outer;
    }
    if body.kind() == "block" {
        block(b, body, Sink::Leave);
    } else {
        b.enter(body);
        evaluate(b, body, Sink::Leave);
    }
}

/// The name of the label in front of a loop or block, or after `break`.
fn label<'s>(b: &Builder<'s>, node: Node<'_>) -> Option<&'s str> {
    child_of_kind(node, "label").map(|label| b.text(label))
}

pub(super) fn block<'s>(b: &mut Builder<'s>, node: Node<'_>, sink: Sink) {
    b.scopes.push(HashMap::new());
    let statements = children(node);
    for (index, &statement) in statements.iter().enumerate() {
        if b.stopped() {
            break;
        }
        let outer = b.enter(statement);
        let last = index + 1 == statements.len();
        self::statement(b, statement, if last { sink } else { Sink::Discard });
        b.lines = outer;
    }
    b.scopes.pop();
}

/// `sink` takes the value when the statement is the block's tail expression.
fn statement<'s>(b: &mut Builder<'s>, node: Node<'_>, sink: Sink) {
    match node.kind() {
        "expression_statement" => {
            let Some(&inner) = children(node).first() else { return };
            let ended = b.text(node).ends_with(';');
            evaluate(b, inner, if ended { Sink::Discard } else { sink });
        }
        "let_declaration" => let_declaration(b, node),
        "const_item" | "static_item" => {
            if let (Some(name), Some(value)) = (field(node, "name"), field(node, "value")) {
                let value = expression(b, value);
                let var = b.declare(b.text(name), VarKind::Local);
                let def = b.bind(var, &value, line(name));
                b.emit(NodeKind::Statement, value.uses, vec![def]);
            }
        }
        "label" | "empty_statement" | "attribute_item" | "inner_attribute_item" | "use_declaration" | "function_item"
        | "function_signature_item" | "struct_item" | "enum_item" | "union_item" | "impl_item" | "trait_item" | "mod_item"
        | "type_item" | "macro_definition" | "foreign_mod_item" | "extern_crate_declaration" | "associated_type" => {}
        _ => evaluate(b, node, sink),
    }
}

fn let_declaration<'s>(b: &mut Builder<'s>, node: Node<'_>) {
    let Some(pattern) = field(node, "pattern") else { return };
    let mutable = child_of_kind(node, "mutable_specifier").is_some();
    let Some(initial) = field(node, "value") else {
        patterns::declare(b, pattern);
        return;
    };
    if let Some(alternative) = field(node, "alternative") {
        let value = expression(b, initial);
        let failed = structures::test(b, value.uses.clone());
        let matched = std::mem::replace(&mut b.current, failed);
        block(b, alternative, Sink::Discard);
        let skipped = std::mem::replace(&mut b.current, matched);
        bind_pattern(b, pattern, &value, mutable);
        b.current.extend(skipped);
        return;
    }
    // `let (a, b) = (x, y)` keeps the elements apart.
    if let Some(pairs) = pairs(pattern, initial) {
        let values: Vec<Value> = pairs.iter().map(|&(_, element)| {
            let value = expression(b, element);
            b.part(value, element)
        }).collect();
        for (&(name, _), value) in pairs.iter().zip(&values) {
            bind_pattern(b, name, value, false);
        }
        return;
    }
    let value = expression(b, initial);
    bind_pattern(b, pattern, &value, mutable);
}

fn is_control(kind: &str) -> bool {
    matches!(
        kind,
        "if_expression" | "match_expression" | "while_expression" | "loop_expression" | "for_expression"
            | "block" | "unsafe_block" | "const_block" | "try_block"
    )
}

/// The value of an expression that contains control flow.
fn control_value(b: &mut Builder<'_>, node: Node<'_>) -> Value {
    let result = b.temporary();
    evaluate(b, node, Sink::Store(result));
    b.result(result)
}

/// Evaluate an expression and hand its value, or that of each of its branches, to `sink`.
pub(super) fn evaluate<'s>(b: &mut Builder<'s>, node: Node<'_>, sink: Sink) {
    let mut node = node;
    while node.kind() == "parenthesized_expression"
        && let Some(&inner) = children(node).first()
    {
        node = inner;
    }
    if !is_control(node.kind()) {
        let value = expression(b, node);
        b.consume(sink, value);
        return;
    }
    b.nested(node, |b| {
        let lines = b.lines;
        match node.kind() {
            "if_expression" => if_expression(b, node, sink),
            "match_expression" => match_expression(b, node, sink),
            "block" => match label(b, node) {
                Some(label) => breakable_value(b, sink, |b, result| {
                    let inner = result.map_or(Sink::Discard, Sink::Store);
                    structures::breakable(b, Some(label), false, result, |b| block(b, node, inner));
                }),
                None => block(b, node, sink),
            },
            "unsafe_block" | "const_block" | "try_block" => {
                if let Some(body) = child_of_kind(node, "block") {
                    block(b, body, sink);
                }
            }
            _ => breakable_value(b, sink, |b, result| loop_expression(b, node, result)),
        }
        b.lines = lines;
        Value::default()
    });
}

/// Run a loop or labelled block whose value its `break`s deliver.
fn breakable_value<'s>(b: &mut Builder<'s>, sink: Sink, run: impl FnOnce(&mut Builder<'s>, Option<VarId>)) {
    let result = (!matches!(sink, Sink::Discard)).then(|| b.temporary());
    let first = b.graph.nodes.len();
    run(b, result);
    let Some(result) = result else { return };
    let place = b.root(result);
    let delivered = b.graph.nodes[first.min(b.graph.nodes.len())..].iter()
        .any(|node| node.defs.iter().any(|def| def.place == place));
    if delivered {
        let value = b.result(result);
        b.consume(sink, value);
    }
}

fn if_expression<'s>(b: &mut Builder<'s>, node: Node<'_>, sink: Sink) {
    let mut ends = Vec::new();
    let mut next = Some(node);
    while let Some(node) = next.take() {
        let (Some(test), Some(consequence)) = (field(node, "condition"), field(node, "consequence")) else { break };
        b.scopes.push(HashMap::new());
        let outer = b.enter_header(node, test);
        let failed = condition(b, test);
        b.lines = outer;
        block(b, consequence, sink);
        b.scopes.pop();
        ends.append(&mut b.current);
        b.current = failed;
        let Some(&alternative) = field(node, "alternative").map(children).as_ref().and_then(|inner| inner.first()) else {
            break;
        };
        if alternative.kind() == "if_expression" {
            next = Some(alternative);
        } else {
            evaluate(b, alternative, sink);
        }
    }
    b.current.extend(ends);
}

/// Test a condition and bind what its `let` patterns name. Returns the false paths.
fn condition<'s>(b: &mut Builder<'s>, node: Node<'_>) -> Vec<Path> {
    match node.kind() {
        "let_chain" => children(node).into_iter().flat_map(|part| condition(b, part)).collect(),
        "let_condition" => {
            let (Some(pattern), Some(value)) = (field(node, "pattern"), field(node, "value")) else { return Vec::new() };
            let outer = b.enter(node);
            let value = expression(b, value);
            let failed = structures::test(b, value.uses.clone());
            bind_pattern(b, pattern, &value, false);
            b.lines = outer;
            failed
        }
        _ => {
            let outer = b.enter(node);
            let value = expression(b, node);
            let failed = structures::test(b, value.uses);
            b.lines = outer;
            failed
        }
    }
}

fn match_expression<'s>(b: &mut Builder<'s>, node: Node<'_>, sink: Sink) {
    let (Some(scrutinee), Some(body)) = (field(node, "value"), field(node, "body")) else { return };
    let outer = b.enter_header(node, scrutinee);
    let value = expression(b, scrutinee);
    let mut choice = Choice::new(b, value.uses.clone());
    b.lines = outer;
    for arm in children(body) {
        let (Some(pattern), Some(result)) = (field(arm, "pattern"), field(arm, "value")) else { continue };
        b.scopes.push(HashMap::new());
        let outer = b.enter_header(pattern, pattern);
        choice.arm(b, value.uses.clone());
        bind_pattern(b, pattern, &value, false);
        if let Some(guard) = field(pattern, "condition") {
            let failed = condition(b, guard);
            choice.guard_failed(b, failed);
        }
        b.lines = outer;
        let outer = b.enter(result);
        evaluate(b, result, sink);
        b.lines = outer;
        b.scopes.pop();
        choice.end_arm(b);
    }
    choice.finish(b, true);
}

fn loop_expression<'s>(b: &mut Builder<'s>, node: Node<'_>, result: Option<VarId>) {
    let Some(body) = field(node, "body") else { return };
    let shape = Loop { label: label(b, node), result, tests_last: false };
    b.scopes.push(HashMap::new());
    match node.kind() {
        "while_expression" => {
            let Some(test) = field(node, "condition") else { return };
            structures::repeat(
                b, &shape,
                |b| {
                    let outer = b.enter_header(node, test);
                    let failed = condition(b, test);
                    b.lines = outer;
                    failed
                },
                |b| block(b, body, Sink::Discard), |_| {}, |_| {},
            );
        }
        "for_expression" => {
            let (Some(pattern), Some(items)) = (field(node, "pattern"), field(node, "value")) else { return };
            let outer = b.enter_header(node, items);
            let mut items = expression(b, items);
            items.place = None;
            structures::repeat(
                b, &shape,
                |b| {
                    let failed = structures::test(b, items.uses.clone());
                    bind_pattern(b, pattern, &items, false);
                    b.lines = outer;
                    failed
                },
                |b| block(b, body, Sink::Discard), |_| {}, |_| {},
            );
        }
        _ => structures::repeat(
            b, &shape, |b| structures::endless(b), |b| block(b, body, Sink::Discard), |_| {}, |_| {},
        ),
    }
    b.scopes.pop();
}
