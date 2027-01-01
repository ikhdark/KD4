//! Reads Python statements and control flow into the flow graph.

use tree_sitter::Node;

use super::builder::Builder;
use super::jumps::Jump;
use super::jumps::Path;
use super::builder::Value;
use super::graph::NodeKind;
use super::graph::VarKind;
use super::locate::Function;
use super::structures;
use super::structures::Choice;
use super::structures::Loop;
use super::syntax::child_of_kind;
use super::syntax::children;
use super::syntax::field;
use super::syntax::line;

mod calls;
mod names;
mod patterns;
mod values;

use values::expression;

pub(super) fn function(b: &mut Builder<'_>, function: &Function<'_>, root: Node<'_>) {
    names::collect_definitions(b, root);
    let Some(body) = field(function.node, "body") else { return };
    names::declare_locals(b, body);
    for &(index, parameter) in &function.parameters {
        let outer = b.enter(parameter);
        names::declare_parameter(b, parameter, VarKind::Parameter);
        patterns::bind_parameter(b, parameter, NodeKind::Parameter(index), &Value::default());
        b.lines = outer;
    }
    block(b, body);
}

fn block(b: &mut Builder<'_>, node: Node<'_>) {
    b.nested(node, |b| {
        for statement in children(node) {
            if b.stopped() {
                break;
            }
            let outer = b.enter(statement);
            self::statement(b, statement);
            b.lines = outer;
        }
        Value::default()
    });
}

/// The block of an `else`, `except` or `finally` clause.
fn clause_body(node: Node<'_>) -> Option<Node<'_>> {
    field(node, "body").or_else(|| child_of_kind(node, "block"))
}

fn statement(b: &mut Builder<'_>, node: Node<'_>) {
    match node.kind() {
        "expression_statement" => {
            for inner in children(node) {
                effect(b, inner);
            }
        }
        "if_statement" => if_statement(b, node),
        "while_statement" | "for_statement" => loop_statement(b, node),
        "match_statement" => match_statement(b, node),
        "try_statement" => try_statement(b, node),
        "with_statement" => with_statement(b, node),
        "return_statement" => {
            let value = children(node).first().map_or_else(Value::default, |&value| expression(b, value));
            b.leave_with(value, true);
        }
        "raise_statement" => {
            let mut value = Value::default();
            for part in children(node) {
                value.join(expression(b, part));
            }
            b.throw(value);
        }
        "break_statement" | "continue_statement" => {
            let repeats = node.kind() == "continue_statement";
            if let Some(target) = b.breakable(None, repeats) {
                b.jump(if repeats { Jump::Continue(target) } else { Jump::Break(target) });
            }
        }
        "delete_statement" => {
            for target in children(node).into_iter().flat_map(|child| {
                if child.kind() == "expression_list" { children(child) } else { vec![child] }
            }) {
                patterns::assign(b, target, Value::default(), true);
            }
        }
        "function_definition" => nested_definition(b, node, &[]),
        "class_definition" => class_definition(b, node),
        "decorated_definition" => {
            let Some(inner) = field(node, "definition") else { return };
            let decorators: Vec<Node<'_>> = children(node).into_iter().filter(|child| child.kind() == "decorator").collect();
            if inner.kind() == "function_definition" {
                nested_definition(b, inner, &decorators);
            } else {
                class_definition(b, inner);
            }
        }
        "import_statement" | "import_from_statement" => {
            for (name, text) in names::imported(b, node) {
                if let Some(var) = b.resolve(text) {
                    let def = b.bind(var, &Value::default(), line(name));
                    b.emit(NodeKind::Statement, Vec::new(), vec![def]);
                }
            }
        }
        "global_statement" | "nonlocal_statement" | "pass_statement" | "future_import_statement" | "type_alias_statement" => {}
        _ => {
            let value = expression(b, node);
            b.discard(value);
        }
    }
}

/// An expression evaluated only for what it does.
fn effect(b: &mut Builder<'_>, node: Node<'_>) {
    let call = if node.kind() == "await" { children(node).first().copied().unwrap_or(node) } else { node };
    let value = match call.kind() {
        "call" => b.nested(call, |b| calls::call(b, call, true)),
        "string" if child_of_kind(call, "interpolation").is_none() => Value::default(),
        _ => expression(b, node),
    };
    b.discard(value);
}

fn nested_definition(b: &mut Builder<'_>, node: Node<'_>, decorators: &[Node<'_>]) {
    let value = b.nested(node, |b| values::nested_function(b, node));
    let Some(var) = field(node, "name").and_then(|name| b.resolve(b.text(name))) else { return };
    let mut all = Value { function: value.function, ..Value::default() };
    let function = value.function;
    all.join(value);
    for &decorator in decorators {
        all.join(expression(b, decorator).read_only());
    }
    all.function = function;
    let def = b.bind(var, &all, line(node));
    b.emit(NodeKind::Statement, all.uses, vec![def]);
}

/// Everything that a class written here can read of the function around it.
fn class_definition(b: &mut Builder<'_>, node: Node<'_>) {
    let mut all = field(node, "superclasses").map_or_else(Value::default, |bases| expression(b, bases).read_only());
    for member in field(node, "body").map(children).unwrap_or_default() {
        let member = field(member, "definition").unwrap_or(member);
        if member.kind() == "function_definition" {
            let value = b.nested(member, |b| values::nested_function(b, member));
            all.join(value.read_only());
        } else if let Some(assignment) = child_of_kind(member, "assignment")
            && let Some(right) = field(assignment, "right")
        {
            all.join(expression(b, right).read_only());
        }
    }
    if let Some(var) = field(node, "name").and_then(|name| b.resolve(b.text(name))) {
        all.function = None;
        let def = b.bind(var, &all, line(node));
        b.emit(NodeKind::Statement, all.uses, vec![def]);
    }
}

pub(super) fn test(b: &mut Builder<'_>, start: Node<'_>, condition: Node<'_>) -> Vec<Path> {
    let outer = b.enter_header(start, condition);
    let value = expression(b, condition);
    let failed = structures::test(b, value.uses);
    b.lines = outer;
    failed
}

fn if_statement(b: &mut Builder<'_>, node: Node<'_>) {
    let mut ends = Vec::new();
    for part in std::iter::once(node).chain(children(node).into_iter().filter(|child| child.kind().ends_with("_clause"))) {
        if part.kind() == "else_clause" {
            if let Some(body) = clause_body(part) {
                block(b, body);
            }
            continue;
        }
        let (Some(condition), Some(consequence)) = (field(part, "condition"), field(part, "consequence")) else { continue };
        let failed = test(b, part, condition);
        block(b, consequence);
        ends.append(&mut b.current);
        b.current = failed;
    }
    b.current.extend(ends);
}

fn loop_statement(b: &mut Builder<'_>, node: Node<'_>) {
    let Some(body) = field(node, "body") else { return };
    let shape = Loop { label: None, result: None, tests_last: false };
    let otherwise = |b: &mut Builder<'_>| {
        if let Some(last) = field(node, "alternative").and_then(clause_body) {
            block(b, last);
        }
    };
    if node.kind() == "while_statement" {
        let Some(condition) = field(node, "condition") else { return };
        structures::repeat(b, &shape, |b| test(b, node, condition), |b| block(b, body), |_| {}, otherwise);
        return;
    }
    let (Some(left), Some(right)) = (field(node, "left"), field(node, "right")) else { return };
    let outer = b.enter_header(node, right);
    let items = expression(b, right);
    let items = Value { place: None, function: None, ..items };
    structures::repeat(
        b, &shape,
        |b| {
            let failed = structures::test(b, items.uses.clone());
            patterns::bind(b, left, NodeKind::Statement, &items);
            b.lines = outer;
            failed
        },
        |b| block(b, body), |_| {}, otherwise,
    );
}

fn match_statement(b: &mut Builder<'_>, node: Node<'_>) {
    let subjects: Vec<Node<'_>> = {
        let mut cursor = node.walk();
        node.children_by_field_name("subject", &mut cursor).collect()
    };
    let (Some(&last), Some(body)) = (subjects.last(), field(node, "body")) else { return };
    let outer = b.enter_header(node, last);
    let mut value = Value::default();
    if let [only] = subjects[..] {
        value = expression(b, only);
    } else {
        for subject in subjects {
            value.join(expression(b, subject));
        }
    }
    let mut choice = Choice::new(b, value.uses.clone());
    b.lines = outer;
    let mut exhaustive = false;
    for case in children(body).into_iter().filter(|child| child.kind() == "case_clause") {
        let patterns: Vec<Node<'_>> = children(case).into_iter().filter(|child| child.kind() == "case_pattern").collect();
        let guard = field(case, "guard");
        let outer = b.enter_header(case, patterns.last().copied().unwrap_or(case));
        choice.arm(b, value.uses.clone());
        for &pattern in &patterns {
            patterns::bind_case(b, pattern, &value);
        }
        b.lines = outer;
        exhaustive |= guard.is_none() && matches!(&patterns[..], [only] if b.text(*only) == "_");
        if let Some(condition) = guard.and_then(|guard| children(guard).first().copied()) {
            let failed = test(b, condition, condition);
            choice.guard_failed(b, failed);
        }
        if let Some(body) = field(case, "consequence") {
            block(b, body);
        }
        choice.end_arm(b);
    }
    choice.finish(b, exhaustive);
}

fn with_statement(b: &mut Builder<'_>, node: Node<'_>) {
    let items = child_of_kind(node, "with_clause").map(children).unwrap_or_default();
    for item in items {
        let outer = b.enter_header(item, item);
        if let Some(value) = field(item, "value") {
            let value = expression(b, value);
            b.discard(value);
        }
        b.lines = outer;
    }
    if let Some(body) = field(node, "body") {
        block(b, body);
    }
}

fn try_statement(b: &mut Builder<'_>, node: Node<'_>) {
    let Some(body) = field(node, "body") else { return };
    let clauses = children(node);
    let of_kind = |kind: &str| clauses.iter().copied().find(|clause| clause.kind() == kind).and_then(clause_body);
    let handlers: Vec<Node<'_>> = clauses.iter().copied().filter(|clause| clause.kind().starts_with("except")).collect();
    let handled = |b: &mut Builder<'_>| {
        if handlers.is_empty() {
            return block(b, body);
        }
        let guarded = structures::guarded(b, |b| block(b, body));
        if let Some(otherwise) = of_kind("else_clause") {
            block(b, otherwise);
        }
        let mut ends = std::mem::take(&mut b.current);
        for &handler in &handlers {
            let value = field(handler, "value");
            let outer = b.enter_header(handler, value.unwrap_or(handler));
            let caught = guarded.handler(b);
            if let Some(alias) = value.and_then(|value| field(value, "alias")) {
                patterns::bind(b, alias, NodeKind::Statement, &caught);
            }
            b.lines = outer;
            if let Some(body) = clause_body(handler) {
                block(b, body);
            }
            ends.append(&mut b.current);
        }
        b.current = ends;
    };
    match of_kind("finally_clause") {
        Some(last) => structures::with_finally(b, handled, |b| block(b, last)),
        None => handled(b),
    }
}
