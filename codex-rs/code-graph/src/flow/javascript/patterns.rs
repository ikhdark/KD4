//! Binds JavaScript names, destructuring patterns and assignment targets.

use tree_sitter::Node;

use super::super::builder::Builder;
use super::super::builder::Value;
use super::super::graph::NodeKind;
use super::super::syntax::children;
use super::super::syntax::field;
use super::super::syntax::pairs;
use super::super::targets::Source;
use super::super::targets::Targets;
use super::names;
use super::values;

/// Write `value` to everything `pattern` names.
pub(super) fn bind(b: &mut Builder<'_>, pattern: Node<'_>, kind: NodeKind, value: &Value) {
    let mut targets = Targets::new(kind);
    collect(b, pattern, value, &Source::of(value), &mut targets, 0);
    targets.emit(b, value);
}

fn collect(b: &mut Builder<'_>, node: Node<'_>, value: &Value, source: &Source, targets: &mut Targets, depth: u8) {
    // No readable pattern nests this deep.
    if depth > 64 {
        return;
    }
    let depth = depth + 1;
    match node.kind() {
        "identifier" | "shorthand_property_identifier_pattern" => {
            let name = b.text(node);
            let var = match b.resolve(name) {
                Some(var) => var,
                None if names::is_definition(b, name) => return,
                None => b.outer(name),
            };
            if node.kind() == "identifier" {
                targets.variable(b, var, value, source, node);
            } else {
                let source = source.field(b, name);
                targets.variable(b, var, value, &source, node);
            }
        }
        "object_pattern" | "array_pattern" => {
            for child in children(node) {
                // An array element stays part of the whole array.
                collect(b, child, value, source, targets, depth);
            }
        }
        "pair_pattern" => {
            let (Some(key), Some(inner)) = (field(node, "key"), field(node, "value")) else { return };
            let source = match key.kind() {
                "property_identifier" => source.field(b, b.text(key)),
                _ => {
                    let key = values::expression(b, key);
                    targets.read(key);
                    source.clone()
                }
            };
            collect(b, inner, value, &source, targets, depth);
        }
        "assignment_pattern" | "object_assignment_pattern" | "required_parameter" | "optional_parameter" => {
            if let Some(default) = field(node, "right").or_else(|| field(node, "value")) {
                let default = values::expression(b, default);
                targets.read(default);
            }
            if let Some(inner) = field(node, "left").or_else(|| field(node, "pattern")) {
                collect(b, inner, value, source, targets, depth);
            }
        }
        "rest_pattern" | "parenthesized_expression" | "non_null_expression" | "as_expression" | "satisfies_expression" => {
            if let Some(&inner) = children(node).first() {
                collect(b, inner, value, source, targets, depth);
            }
        }
        "member_expression" | "subscript_expression" => {
            let written = values::expression(b, node);
            targets.place(b, written, false, node);
        }
        _ => {}
    }
}

/// `[a, b] = [x, y]` keeps the elements apart. False when the two sides do not pair up.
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

/// `target = value`, or with `compound` an update such as `target += value`.
pub(super) fn assign(b: &mut Builder<'_>, target: Node<'_>, value: Value, compound: bool) {
    let mut value = value;
    if matches!(target.kind(), "array_pattern" | "object_pattern") && !value.uses.is_empty() {
        // `[a, b] = [b, a]` reads both before it writes either.
        value = b.step_value(value, b.lines);
        value.place = None;
    }
    if !compound {
        b.settle(&mut value, target);
        return bind(b, target, NodeKind::Statement, &value);
    }
    let written = values::expression(b, target);
    let mut targets = Targets::new(NodeKind::Statement);
    match written.place {
        Some(place) if !b.graph.places.is_field(place) && !written.partial => {
            targets.read(written);
            let var = b.graph.places.var(place);
            let source = Source { place: None, part: false };
            targets.variable(b, var, &value, &source, target);
        }
        _ => targets.place(b, written, true, target),
    }
    targets.emit(b, &value);
}
