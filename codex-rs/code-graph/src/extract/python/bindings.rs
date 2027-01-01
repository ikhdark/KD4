//! Finds the names that Python functions, parameters and assignments bind.

use tree_sitter::Node;

use super::Level;
use super::Walker;
use crate::extract::tree::field;
use crate::extract::tree::lexical::Binding;
use crate::extract::tree::lexical::Definition;
use crate::extract::tree::named_children;
use crate::facts::Arity;
use crate::facts::ExprId;
use crate::facts::ReferenceKind;
use crate::facts::SymbolKind;
use crate::facts::TypeExpr;

impl<'t> Walker<'t, '_, '_> {
    /// The single targets of a target list. Only a target that stands alone has the value's type.
    pub(super) fn targets(&self, target: Node<'t>, value: ExprId) -> Vec<(Node<'t>, ExprId)> {
        let mut found = Vec::new();
        let mut pending = vec![(target, value)];
        while let Some((node, value)) = pending.pop() {
            match node.kind() {
                "pattern_list" | "tuple_pattern" | "list_pattern" | "list_splat_pattern"
                | "tuple" | "list" | "expression_list" => {
                    let parts = named_children(node).into_iter().rev();
                    pending.extend(parts.map(|part| (part, self.scopes.unknown)));
                }
                "as_pattern_target" | "parenthesized_expression" => {
                    pending.extend(node.named_child(0).map(|inner| (inner, value)));
                }
                "comment" => {}
                _ => found.push((node, value)),
            }
        }
        found
    }

    /// Binds the targets of `for`, `with`, `except` and `:=`, which never define symbols.
    pub(super) fn bind_local(&mut self, target: Node<'t>, value: ExprId) {
        for (target, value) in self.targets(target, value) {
            if target.kind() == "identifier" && self.level() != Level::Function {
                let name = self.text(target);
                self.scopes.declare(name, Binding::Local(value));
            } else {
                self.assign(target, value, target);
            }
        }
    }

    /// Assigns to a local, a field or a name of the module from inside a function.
    pub(super) fn assign(&mut self, target: Node<'t>, value: ExprId, statement: Node<'t>) {
        match target.kind() {
            "identifier" => {
                let name = self.text(target);
                match self.scopes.lookup(name) {
                    Some(Binding::Local(_)) => self.scopes.declare(name, Binding::Local(value)),
                    Some(Binding::Symbol) => {}
                    None => self.refer_bare(target, ReferenceKind::Write, None),
                }
            }
            "attribute" if self.defines_field(target) => {
                let context = self.scopes.context();
                let Some(name) = field(target, "attribute") else {
                    return;
                };
                self.scopes.define(Definition {
                    parent: context.owner_symbol,
                    owner: context.owner,
                    value_type: self.scopes.written_name(value),
                    visibility: super::definitions::visibility(self.text(name)),
                    ..Definition::new(self.text(name), name, SymbolKind::Field, statement)
                });
            }
            "attribute" => self.attribute(target, ReferenceKind::Write, None),
            _ => self.queue(Some(target)),
        }
    }

    /// The first `self.name = ..` of an initializer defines the field.
    fn defines_field(&mut self, target: Node<'t>) -> bool {
        let context = self.scopes.context();
        let Some(class) = context.owner_symbol.filter(|_| context.constructor) else {
            return false;
        };
        let Some((object, name)) = field(target, "object").zip(field(target, "attribute")) else {
            return false;
        };
        let owner = self.scopes.builder.expression(TypeExpr::Owner);
        let on_self = object.kind() == "identifier"
            && matches!(self.scopes.lookup(self.text(object)), Some(Binding::Local(value)) if value == owner);
        let name = self.scopes.builder.intern(self.text(name));
        on_self && self.fields.insert((class, name))
    }

    /// Something that is assigned to without defining it.
    pub(super) fn write(&mut self, target: Node<'t>) {
        for (target, _) in self.targets(target, self.scopes.unknown) {
            match target.kind() {
                "identifier" => self.refer_bare(target, ReferenceKind::Write, None),
                "attribute" => self.attribute(target, ReferenceKind::Write, None),
                _ => self.queue(Some(target)),
            }
        }
    }

    /// Declares parameters. `receiver` is the type of the first one in a method.
    pub(super) fn declare_parameters(&mut self, function: Node<'t>, receiver: Option<ExprId>) {
        let mut receiver = receiver;
        for parameter in field(function, "parameters")
            .map(named_children)
            .unwrap_or_default()
        {
            let Some(name) = parameter_name(parameter) else {
                continue;
            };
            let value = match (
                receiver.take(),
                field(parameter, "type"),
                field(parameter, "value"),
            ) {
                (Some(receiver), _, _) => receiver,
                // `*args: Store` is a tuple of them.
                _ if matches!(
                    name.kind(),
                    "list_splat_pattern" | "dictionary_splat_pattern"
                ) =>
                {
                    self.scopes.unknown
                }
                (None, Some(written), _) => self.scopes.written(self.text(written)),
                (None, None, Some(default)) => self.type_of(default),
                (None, None, None) => self.scopes.unknown,
            };
            let name = if name.kind() == "identifier" {
                Some(name)
            } else {
                name.named_child(0)
            };
            if let Some(name) = name {
                let name = self.text(name);
                self.scopes.declare(name, Binding::Local(value));
            }
        }
    }

    /// Counts keyword-only parameters as well, since calls count their keyword arguments.
    pub(super) fn arity(&self, function: Node<'t>, skip_first: bool) -> Arity {
        let mut required = 0;
        let mut count = 0;
        let mut variadic = false;
        let parameters = field(function, "parameters")
            .map(named_children)
            .unwrap_or_default();
        let parameters = parameters
            .into_iter()
            .filter_map(|parameter| Some((parameter, parameter_name(parameter)?)));
        for (parameter, name) in parameters.skip(usize::from(skip_first)) {
            if name.kind() != "identifier" {
                variadic = true;
                continue;
            }
            count += 1;
            required += usize::from(field(parameter, "value").is_none());
        }
        let max = if variadic {
            u16::MAX
        } else {
            Arity::exactly(count).max
        };
        Arity {
            min: Arity::exactly(required).min,
            max,
        }
    }

    /// Declares everything a function body binds. Python decides per function, not per block.
    pub(super) fn hoist(&mut self, body: Node<'t>) {
        let mut locals = Vec::new();
        let mut symbols = Vec::new();
        let mut outer = Vec::new();
        let mut cursor = body.walk();
        'body: loop {
            let node = cursor.node();
            let mut enters = true;
            match node.kind() {
                "function_definition" | "class_definition" => {
                    symbols.extend(field(node, "name").map(|name| self.text(name)));
                    enters = false;
                }
                "import_statement" | "import_from_statement" => {
                    symbols.extend(self.imported_names(node));
                    enters = false;
                }
                "global_statement" | "nonlocal_statement" => {
                    outer.extend(named_children(node).into_iter().map(|name| self.text(name)));
                    enters = false;
                }
                "assignment" | "augmented_assignment" | "for_statement" => {
                    locals.extend(field(node, "left"))
                }
                "named_expression" => locals.extend(field(node, "name")),
                "as_pattern_target" => locals.push(node),
                "case_pattern" => {
                    locals.extend(case_names(node).captures);
                    enters = false;
                }
                "lambda" | "string" => enters = false,
                _ => {}
            }
            if enters && cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    break 'body;
                }
            }
        }
        for name in symbols {
            self.scopes.declare(name, Binding::Symbol);
        }
        let unknown = self.scopes.unknown;
        for target in locals {
            for (name, _) in self.targets(target, unknown) {
                let text = self.text(name);
                if matches!(name.kind(), "identifier" | "dotted_name") && !outer.contains(&text) {
                    self.scopes.declare_if_new(text, Binding::Local(unknown));
                }
            }
        }
    }
}

/// What the parts of a `case` pattern are.
#[derive(Default)]
pub(super) struct CaseNames<'t> {
    pub(super) captures: Vec<Node<'t>>,
    /// Dotted names, which are compared with.
    pub(super) values: Vec<Node<'t>>,
    pub(super) classes: Vec<Node<'t>>,
}

pub(super) fn case_names(pattern: Node<'_>) -> CaseNames<'_> {
    let mut found = CaseNames::default();
    let mut pending = vec![pattern];
    while let Some(part) = pending.pop() {
        match part.kind() {
            "dotted_name" if part.named_child_count() == 1 => found.captures.push(part),
            "dotted_name" => found.values.push(part),
            "identifier" => found.captures.push(part),
            "class_pattern" => {
                for child in named_children(part) {
                    if child.kind() == "dotted_name" {
                        found.classes.push(child)
                    } else {
                        pending.push(child)
                    }
                }
            }
            // The first child is the keyword itself.
            "keyword_pattern" => pending.extend(named_children(part).into_iter().skip(1)),
            _ => pending.extend(named_children(part)),
        }
    }
    found
}
/// The identifier or splat pattern of a parameter. `None` for separators.
fn parameter_name(parameter: Node<'_>) -> Option<Node<'_>> {
    match parameter.kind() {
        "identifier" | "list_splat_pattern" | "dictionary_splat_pattern" => Some(parameter),
        "default_parameter" | "typed_default_parameter" => field(parameter, "name"),
        "typed_parameter" => parameter.named_child(0),
        _ => None,
    }
}
