//! Reads JavaScript calls.

use tree_sitter::Node;

use super::super::builder::Builder;
use super::super::builder::Value;
use super::super::invocation;
use super::super::invocation::Invocation;
use super::super::methods;
use super::super::methods::MethodEffect;
use super::super::syntax::children;
use super::super::syntax::field;
use super::functions;
use super::values;

/// `for_effect` when nothing uses the result.
pub(super) fn call(b: &mut Builder<'_>, node: Node<'_>, for_effect: bool) -> Value {
    let Some(mut function) = field(node, "function").or_else(|| field(node, "constructor")) else { return Value::default() };
    while matches!(function.kind(), "parenthesized_expression" | "non_null_expression")
        && let Some(&inner) = children(function).first()
    {
        function = inner;
    }
    let list = field(node, "arguments");
    let arguments = list.map(children).unwrap_or_default();
    let mut call = Invocation::new(node);
    call.argument_list = list;
    let mut held = None;
    let mut effect = MethodEffect::Reads;
    match function.kind() {
        "member_expression" => {
            call.name = field(function, "property");
            if let Some(receiver) = field(function, "object") {
                call.qualifier = Some(crate::facts::one_line(b.text(receiver), super::super::QUALIFIER_BYTES));
                call.receiver = Some(values::expression(b, receiver));
            }
            if node.kind() == "call_expression" {
                effect = call.name.map_or(MethodEffect::Unknown, |name| methods::javascript(b.text(name)));
            }
        }
        "identifier" => {
            call.name = Some(function);
            held = b.resolve(b.text(function));
            // A function from outside is named by the call itself.
            if held.is_some() {
                call.callee = values::name(b, function);
            }
        }
        _ => call.callee = values::expression(b, function),
    }
    call.callee = std::mem::take(&mut call.callee).read_only();
    let mut receiver = call.receiver.take();
    let first = b.graph.nodes.len();
    call.arguments = invocation::arguments(b, &arguments, receiver.as_mut(), functions::is_function, |b, node| {
        let value = values::expression(b, node);
        if held.is_some() && !value.uses.is_empty() { b.evaluated(value) } else { value }
    });
    if let Some(var) = held {
        invocation::late_arguments(b, var, first, &call.arguments);
    }
    call.receiver = receiver;
    call.affect_receiver(b, effect);
    if effect != MethodEffect::Lends {
        // Other methods usually build a new value.
        call.lends.clear();
    }
    let keeps = call.name.is_some_and(|name| methods::keeps_arguments(b.text(name)));
    call.affect_shared_arguments(b, for_effect, keeps);
    call.emit(b)
}

/// The values that a template string inserts.
pub(super) fn template(b: &mut Builder<'_>, node: Node<'_>) -> Value {
    let mut all = Value::default();
    for part in children(node).into_iter().filter(|part| part.kind() == "template_substitution") {
        for inner in children(part) {
            b.settle(&mut all, inner);
            let value = values::expression(b, inner);
            let value = b.part(value, inner);
            all.join(value);
        }
    }
    all.read_only()
}
