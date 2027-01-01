//! Reads Rust calls.

use tree_sitter::Node;

use super::super::builder::Builder;
use super::super::builder::Value;
use super::super::invocation;
use super::super::invocation::Invocation;
use super::super::methods;
use super::super::methods::MethodEffect;
use super::super::syntax::children;
use super::super::syntax::field;
use super::super::syntax::line;
use super::super::syntax::text;
use super::values;

/// `Some(..)`, `Error::Io(..)` and other tuple constructors only wrap their arguments.
pub(super) fn is_constructor(b: &Builder<'_>, call: Node<'_>) -> bool {
    let Some(function) = field(call, "function") else { return false };
    let name = if function.kind() == "scoped_identifier" { field(function, "name") } else { Some(function) };
    name.is_some_and(|name| name.kind() == "identifier" && b.text(name).starts_with(|first: char| first.is_uppercase()))
}

fn is_function(kind: &str) -> bool {
    kind == "closure_expression"
}

pub(super) fn call(b: &mut Builder<'_>, node: Node<'_>) -> Value {
    let Some(mut function) = field(node, "function") else { return Value::default() };
    let list = field(node, "arguments");
    let arguments = list.map(children).unwrap_or_default();
    if is_constructor(b, node) {
        let values = invocation::arguments(b, &arguments, None, is_function, values::expression);
        let mut all = Value::default();
        for value in values {
            all.join(value);
        }
        return Value { function: None, ..all };
    }
    if function.kind() == "generic_function" {
        function = field(function, "function").unwrap_or(function);
    }
    let mut call = Invocation::new(node);
    call.argument_list = list;
    let mut held = None;
    match function.kind() {
        "field_expression" => {
            call.name = field(function, "field");
            if let Some(receiver) = field(function, "value") {
                call.qualifier = Some(crate::facts::one_line(b.text(receiver), super::super::QUALIFIER_BYTES));
                call.receiver = Some(values::expression(b, receiver));
            }
        }
        "scoped_identifier" => {
            call.name = field(function, "name");
            call.qualifier = field(function, "path").map(|path| b.text(path).into());
        }
        "identifier" => {
            call.name = Some(function);
            held = b.resolve(b.text(function));
            if let Some(var) = held {
                call.callee = values::variable(b, var, line(function)).read_only();
            }
        }
        _ => call.callee = values::expression(b, function).read_only(),
    }
    let mut receiver = call.receiver.take();
    let first = b.graph.nodes.len();
    call.arguments = invocation::arguments(b, &arguments, receiver.as_mut(), is_function, |b, node| {
        let value = values::expression(b, node);
        match held {
            // The variable may hold a closure: its parameters get these values.
            Some(_) if !value.uses.is_empty() => b.evaluated(value),
            _ => value,
        }
    });
    if let Some(var) = held {
        invocation::late_arguments(b, var, first, &call.arguments);
    }
    call.receiver = receiver;
    let effect = match (call.name, function.kind()) {
        (Some(name), "field_expression") => methods::rust(text(name, b.source)),
        _ => MethodEffect::Reads,
    };
    call.affect_receiver(b, effect);
    let name = call.name.map(|name| b.text(name)).unwrap_or_default();
    if methods::reaches_shared_value(name) {
        call.reach_clones(b);
    }
    if name == "clone" {
        let original = call.receiver.as_ref().or(call.arguments.first());
        call.clone_of = original.and_then(|value| value.place);
    }
    call.write_through_arguments(|index| arguments[index].kind() == "reference_expression");
    call.emit(b)
}
