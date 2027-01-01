//! Reads Python calls.

use tree_sitter::Node;

use super::super::builder::Builder;
use super::super::builder::Value;
use super::super::invocation;
use super::super::invocation::Invocation;
use super::super::methods;
use super::super::methods::MethodEffect;
use super::super::syntax::children;
use super::super::syntax::field;
use super::values;

fn is_function(kind: &str) -> bool {
    kind == "lambda"
}

/// `for_effect` when nothing uses the result.
pub(super) fn call(b: &mut Builder<'_>, node: Node<'_>, for_effect: bool) -> Value {
    let Some(function) = field(node, "function") else { return Value::default() };
    let list = field(node, "arguments");
    let written = match list {
        // `any(x for x in y)` has the generator in place of the list.
        Some(list) if list.kind() != "argument_list" => vec![list],
        Some(list) => children(list),
        None => Vec::new(),
    };
    let mut call = Invocation::new(node);
    call.argument_list = list;
    let mut held = None;
    let mut effect = MethodEffect::Reads;
    match function.kind() {
        "attribute" => {
            call.name = field(function, "attribute");
            if let Some(receiver) = field(function, "object") {
                call.qualifier = Some(crate::facts::one_line(b.text(receiver), super::super::QUALIFIER_BYTES));
                call.receiver = Some(values::expression(b, receiver));
            }
            effect = call.name.map_or(MethodEffect::Unknown, |name| methods::python(b.text(name)));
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
    let mut nodes = Vec::with_capacity(written.len());
    for (index, &argument) in written.iter().enumerate() {
        if argument.kind() == "keyword_argument"
            && let (Some(name), Some(value)) = (field(argument, "name"), field(argument, "value"))
        {
            call.keywords.push((index as u16, b.text(name).into()));
            nodes.push(value);
        } else {
            nodes.push(argument);
        }
    }
    let mut receiver = call.receiver.take();
    let first = b.graph.nodes.len();
    call.arguments = invocation::arguments(b, &nodes, receiver.as_mut(), is_function, |b, node| {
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
