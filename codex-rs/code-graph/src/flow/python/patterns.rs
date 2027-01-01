//! Binds Python names, unpacking targets and `case` captures.

use tree_sitter::Node;

use super::super::builder::Builder;
use super::super::builder::Value;
use super::super::graph::NodeKind;
use super::super::graph::VarId;
use super::super::syntax::children;
use super::super::syntax::field;
use super::super::syntax::pairs;
use super::super::targets::Source;
use super::super::targets::Targets;
use super::names;
use super::values;

fn variable(b: &mut Builder<'_>, node: Node<'_>) -> VarId {
    let name = b.text(node);
    b.resolve(name).unwrap_or_else(|| b.outer(name))
}

/// Write `value` to everything `target` names.
pub(super) fn bind(b: &mut Builder<'_>, target: Node<'_>, kind: NodeKind, value: &Value) {
    let mut targets = Targets::new(kind);
    collect(b, target, value, &mut targets, 0);
    targets.emit(b, value);
}

fn collect(b: &mut Builder<'_>, node: Node<'_>, value: &Value, targets: &mut Targets, depth: u8) {
    // No readable target nests this deep.
    if depth > 64 {
        return;
    }
    match node.kind() {
        "identifier" => {
            let var = variable(b, node);
            targets.variable(b, var, value, &Source::of(value), node);
        }
        "attribute" | "subscript" => {
            let written = values::expression(b, node);
            targets.place(b, written, false, node);
        }
        _ => {
            for child in children(node) {
                collect(b, child, value, targets, depth + 1);
            }
        }
    }
}

pub(super) fn bind_parameter(b: &mut Builder<'_>, parameter: Node<'_>, kind: NodeKind, value: &Value) {
    let Some(name) = names::parameter_name(parameter) else { return };
    let mut targets = Targets::new(kind);
    if let Some(default) = field(parameter, "value") {
        let default = values::expression(b, default);
        targets.read(default);
    }
    let var = variable(b, name);
    targets.variable(b, var, value, &Source::of(value), name);
    targets.emit(b, value);
}

/// Bind what a `case` pattern captures of the matched value.
pub(super) fn bind_case(b: &mut Builder<'_>, pattern: Node<'_>, value: &Value) {
    let mut captured = Vec::new();
    names::captures(b, pattern, &mut captured);
    let mut targets = Targets::new(NodeKind::Statement);
    for name in captured {
        let var = variable(b, name);
        targets.variable(b, var, value, &Source::of(value), name);
    }
    targets.emit(b, value);
}

/// `a, b = x, y` keeps the elements apart. False when the two sides do not pair up.
pub(super) fn assign_pairs(b: &mut Builder<'_>, targets: Node<'_>, values: Node<'_>) -> bool {
    let Some(pairs) = pairs(targets, values) else { return false };
    let values: Vec<Value> = pairs.iter().map(|&(_, element)| {
        let value = values::expression(b, element);
        Value { place: None, ..b.step_value(value, b.lines) }
    }).collect();
    for (&(target, _), value) in pairs.iter().zip(&values) {
        bind(b, target, NodeKind::Statement, value);
    }
    true
}

/// `target = value`, or with `compound` an update such as `target += value` or `del target`.
pub(super) fn assign(b: &mut Builder<'_>, target: Node<'_>, value: Value, compound: bool) {
    let mut value = value;
    if !compound {
        b.settle(&mut value, target);
        return bind(b, target, NodeKind::Statement, &value);
    }
    let written = values::expression(b, target);
    let mut targets = Targets::new(NodeKind::Statement);
    match written.place {
        Some(place) if !b.graph.places.is_field(place) && !written.partial => {
            // `a += b` may also change the object that `a` shares with other names.
            targets.read(written.clone());
            targets.place(b, written, true, target);
        }
        _ => targets.place(b, written, true, target),
    }
    targets.emit(b, &value);
}
