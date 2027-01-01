//! Binds the names of Rust patterns.

use tree_sitter::Node;

use super::super::aliases;
use super::super::builder::Builder;
use super::super::builder::Value;
use super::super::graph::NodeKind;
use super::super::graph::PlaceId;
use super::super::graph::Slot;
use super::super::graph::Use;
use super::super::graph::VarKind;
use super::super::syntax::child_of_kind;
use super::super::syntax::children;
use super::super::syntax::field;
use super::super::syntax::line;

struct Binding<'t> {
    name: Node<'t>,
    /// The part of the matched value that this name gets.
    place: Option<PlaceId>,
    mutable: bool,
    /// `ref mut`.
    lends: bool,
}

#[derive(Clone, Copy, Default)]
struct Mode {
    mutable: bool,
    lends: bool,
}

fn collect<'t>(
    b: &mut Builder<'_>, node: Node<'t>, place: Option<PlaceId>, mode: Mode, depth: u8, found: &mut Vec<Binding<'t>>,
) {
    // No readable pattern nests this deep.
    if depth > 64 {
        return;
    }
    let mut inner = |b: &mut Builder<'_>, node, place, mode| collect(b, node, place, mode, depth + 1, found);
    match node.kind() {
        "identifier" | "shorthand_field_identifier" => {
            let text = b.text(node);
            // An uppercase name is a constant or a unit variant.
            if !text.starts_with(|first: char| first.is_uppercase()) && !found.iter().any(|known| b.text(known.name) == text) {
                found.push(Binding { name: node, place, mutable: mode.mutable, lends: mode.lends });
            }
        }
        "self" => found.push(Binding { name: node, place, mutable: mode.mutable, lends: mode.lends }),
        "match_pattern" => {
            let condition = field(node, "condition");
            for child in children(node) {
                if Some(child) != condition {
                    inner(b, child, place, mode);
                }
            }
        }
        "mut_pattern" => {
            for child in children(node) {
                inner(b, child, place, Mode { mutable: true, ..mode });
            }
        }
        "ref_pattern" => {
            let lends = children(node).iter().any(|child| child.kind() == "mut_pattern")
                || child_of_kind(node, "mutable_specifier").is_some();
            for child in children(node) {
                inner(b, child, place, Mode { lends, ..mode });
            }
        }
        "tuple_pattern" => {
            let parts = children(node);
            let exact = parts.iter().all(|part| part.kind() != "remaining_field_pattern");
            for (index, part) in parts.into_iter().enumerate() {
                let place = place.map(|place| if exact { b.graph.places.field(place, &index.to_string()).0 } else { place });
                inner(b, part, place, mode);
            }
        }
        "tuple_struct_pattern" => {
            let path = field(node, "type");
            for child in children(node) {
                if Some(child) != path {
                    inner(b, child, place, mode);
                }
            }
        }
        "struct_pattern" => {
            let path = field(node, "type");
            for child in children(node) {
                if Some(child) != path {
                    inner(b, child, place, mode);
                }
            }
        }
        "field_pattern" => {
            let Some(name) = field(node, "name") else { return };
            let place = place.map(|place| b.graph.places.field(place, b.text(name)).0);
            let mode = Mode {
                mutable: mode.mutable || child_of_kind(node, "mutable_specifier").is_some(),
                lends: child_of_kind(node, "ref").is_some() && child_of_kind(node, "mutable_specifier").is_some(),
            };
            inner(b, field(node, "pattern").unwrap_or(name), place, mode);
        }
        "scoped_identifier" | "range_pattern" | "macro_invocation" | "const_block" | "remaining_field_pattern" => {}
        kind if kind.ends_with("_literal") => {}
        _ => {
            for child in children(node) {
                inner(b, child, place, mode);
            }
        }
    }
}

/// Declare the names of `let pattern;`.
pub(super) fn declare(b: &mut Builder<'_>, pattern: Node<'_>) {
    let mut found = Vec::new();
    collect(b, pattern, None, Mode::default(), 0, &mut found);
    for binding in found {
        b.declare(b.text(binding.name), VarKind::Local);
    }
}

/// Bind every name in `pattern` to its part of `value`.
pub(super) fn bind_pattern(b: &mut Builder<'_>, pattern: Node<'_>, value: &Value, mutable: bool) {
    bind(b, pattern, NodeKind::Statement, value, Mode { mutable, lends: false }, false);
}

/// Bind the parameter of a function or closure.
pub(super) fn bind_parameter(b: &mut Builder<'_>, parameter: Node<'_>, kind: NodeKind, value: &Value) {
    let mutable = child_of_kind(parameter, "mutable_specifier").is_some();
    if parameter.kind() == "self_parameter" {
        // `&mut self` lends; `mut self` is only a binding.
        let typed = b.text(parameter);
        let lends = typed.contains("&mut") || typed.contains("mut self") && typed.starts_with('&');
        if let Some(receiver) = child_of_kind(parameter, "self") {
            bind(b, receiver, kind, value, Mode { mutable, lends: false }, lends);
            if let Some(var) = b.resolve("self") {
                b.graph.places.vars[var as usize].shared = !lends && typed.starts_with('&');
            }
        }
        return;
    }
    let typed = field(parameter, "type");
    let typed = typed.map(|typed| b.text(typed)).unwrap_or_default();
    let reference = typed.contains('&') && typed.contains("mut ");
    let pattern = field(parameter, "pattern").unwrap_or(parameter);
    bind(b, pattern, kind, value, Mode { mutable, lends: false }, reference);
    if !reference
        && typed.starts_with('&')
        && pattern.kind() == "identifier"
        && let Some(var) = b.resolve(b.text(pattern))
    {
        b.graph.places.vars[var as usize].shared = true;
    }
}

fn bind(b: &mut Builder<'_>, pattern: Node<'_>, kind: NodeKind, value: &Value, mode: Mode, reference: bool) {
    let mut found = Vec::new();
    let whole = value.place.filter(|_| !value.partial);
    collect(b, pattern, whole, mode, 0, &mut found);
    let parameter = matches!(kind, NodeKind::Parameter(_));
    if found.is_empty() {
        if parameter || !matches!(pattern.kind(), "match_pattern" | "_") {
            b.emit(kind, value.uses.clone(), Vec::new());
        }
        return;
    }
    let lent = value.place.filter(|place| value.borrows.contains(place));
    let mut defs = Vec::new();
    for binding in found {
        let var = b.declare(b.text(binding.name), if parameter { VarKind::Parameter } else { VarKind::Local });
        let at = line(binding.name);
        // A part of a lent place lends only that part.
        let own = Value {
            borrows: match binding.place {
                Some(place) if lent.is_some() => vec![place],
                _ => value.borrows.clone(),
            },
            function: value.function,
            clone_of: value.clone_of,
            ..Value::default()
        };
        let def = b.bind(var, &own, at);
        if binding.lends && let Some(place) = binding.place.or(value.place) {
            aliases::link(&mut b.graph.places, def.place, place);
        }
        let variable = &mut b.graph.places.vars[var as usize];
        variable.mutable = binding.mutable;
        variable.reference |= reference || binding.lends;
        match binding.place {
            Some(place) if Some(place) != value.place => {
                let read = value.uses.first().is_some_and(|read| read.anytime);
                let uses = vec![Use { place, line: at, slot: Slot::Operand, anytime: read }];
                b.emit(kind, uses, vec![def]);
            }
            _ => defs.push(def),
        }
    }
    if !defs.is_empty() {
        b.emit(kind, value.uses.clone(), defs);
    }
}
