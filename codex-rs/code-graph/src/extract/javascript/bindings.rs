//! Finds the names that JavaScript patterns, parameters and blocks declare.

use tree_sitter::Node;

use super::Walker;
use crate::extract::tree::field;
use crate::extract::tree::lexical::Binding;
use crate::extract::tree::named_children;
use crate::facts::Arity;
use crate::facts::ExprId;

/// One name of a destructuring pattern, or another place that it assigns to.
pub(super) struct Leaf<'t> {
    pub(super) node: Node<'t>,
    pub(super) value: ExprId,
    /// The property it is taken from, when the pattern reads only that one.
    pub(super) key: Option<Node<'t>>,
}

#[derive(Default)]
pub(super) struct Pattern<'t> {
    pub(super) leaves: Vec<Leaf<'t>>,
    /// Default values and computed keys, which are ordinary expressions.
    pub(super) expressions: Vec<Node<'t>>,
}

pub(super) fn is_function(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "arrow_function" | "function_expression" | "generator_function"
    )
}

impl<'t> Walker<'t, '_, '_> {
    pub(super) fn pattern(&mut self, pattern: Node<'t>, value: ExprId) -> Pattern<'t> {
        let unknown = self.scopes.unknown;
        let mut found = Pattern::default();
        let mut pending = vec![Leaf {
            node: pattern,
            value,
            key: None,
        }];
        while let Some(Leaf { node, value, key }) = pending.pop() {
            match node.kind() {
                "object_pattern" => {
                    for child in named_children(node) {
                        let (key, target) = match child.kind() {
                            "pair_pattern" => (field(child, "key"), field(child, "value")),
                            "object_assignment_pattern" => {
                                found.expressions.extend(field(child, "right"));
                                (field(child, "left"), field(child, "left"))
                            }
                            "shorthand_property_identifier_pattern" => (Some(child), Some(child)),
                            _ => (None, Some(child)),
                        };
                        let value = match key {
                            Some(key) if key.kind() == "computed_property_name" => {
                                found.expressions.push(key);
                                unknown
                            }
                            Some(key) => {
                                let name = self.text(key);
                                self.scopes.member_type(value, name, false)
                            }
                            None => unknown,
                        };
                        // A nested pattern reads a property of a property.
                        let key = key.filter(|_| node == pattern);
                        pending.extend(target.map(|node| Leaf { node, value, key }));
                    }
                }
                "array_pattern" => {
                    pending.extend(named_children(node).into_iter().map(|node| Leaf {
                        node,
                        value: unknown,
                        key: None,
                    }));
                }
                "assignment_pattern" => {
                    let default = field(node, "right");
                    found.expressions.extend(default);
                    let value = match default {
                        Some(default) if value == unknown => self.type_of(default),
                        _ => value,
                    };
                    pending.extend(field(node, "left").map(|node| Leaf { node, value, key }));
                }
                "rest_pattern" => {
                    pending.extend(node.named_child(0).map(|node| Leaf {
                        node,
                        value,
                        key: None,
                    }));
                }
                "comment" => {}
                _ => found.leaves.push(Leaf { node, value, key }),
            }
        }
        // The last name was taken from the stack first.
        found.leaves.reverse();
        found
    }

    /// Declares the names of a pattern as locals and queues the expressions inside it.
    pub(super) fn bind_pattern(&mut self, pattern: Node<'t>, value: ExprId) {
        let pattern = self.pattern(pattern, value);
        for leaf in pattern.leaves {
            let name = self.text(leaf.node);
            self.scopes.declare(name, Binding::Local(leaf.value));
        }
        self.queue_all(pattern.expressions);
    }

    pub(super) fn written_type(&mut self, annotation: Node<'t>) -> ExprId {
        let text = annotation
            .named_child(0)
            .map(|node| self.text(node))
            .unwrap_or_default();
        self.scopes.written(text)
    }

    /// Declares parameters. Their default values and types are read with the parameter list.
    pub(super) fn declare_parameters(&mut self, function: Node<'t>) {
        let unknown = self.scopes.unknown;
        let single = field(function, "parameter");
        let list = field(function, "parameters")
            .map(named_children)
            .unwrap_or_default();
        for parameter in single.into_iter().chain(list) {
            let pattern = field(parameter, "pattern").unwrap_or(parameter);
            let value = match (field(parameter, "type"), field(parameter, "value")) {
                (Some(annotation), _) => self.written_type(annotation),
                (None, Some(default)) => self.type_of(default),
                (None, None) => unknown,
            };
            for leaf in self.pattern(pattern, value).leaves {
                let name = self.text(leaf.node);
                self.scopes.declare(name, Binding::Local(leaf.value));
            }
        }
    }

    pub(super) fn arity(&self, function: Node<'t>) -> Arity {
        if field(function, "parameter").is_some() {
            return Arity::exactly(1);
        }
        let mut count = 0;
        let mut required = 0;
        let mut variadic = false;
        for parameter in field(function, "parameters")
            .map(named_children)
            .unwrap_or_default()
        {
            let pattern = field(parameter, "pattern").unwrap_or(parameter);
            match pattern.kind() {
                "comment" | "this" => continue,
                "rest_pattern" => {
                    variadic = true;
                    continue;
                }
                _ => count += 1,
            }
            let optional = parameter.kind() == "optional_parameter"
                || pattern.kind() == "assignment_pattern"
                || field(parameter, "value").is_some();
            if !optional {
                required = count;
            }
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

    pub(super) fn declare_type_parameters(&mut self, node: Node<'t>) {
        for parameter in field(node, "type_parameters")
            .map(named_children)
            .unwrap_or_default()
        {
            self.declare_type_name(field(parameter, "name"));
        }
    }

    /// Declares what the statements of one block introduce, before any of them is read.
    pub(super) fn declare_lexical(&mut self, statements: &[Node<'t>]) {
        for statement in statements {
            match statement.kind() {
                "lexical_declaration" => self.declare_variables(*statement),
                "function_declaration"
                | "generator_function_declaration"
                | "class_declaration"
                | "abstract_class_declaration"
                | "interface_declaration"
                | "type_alias_declaration"
                | "enum_declaration" => {
                    if let Some(name) = field(*statement, "name") {
                        let name = self.text(name);
                        self.scopes.declare(name, Binding::Symbol);
                    }
                }
                _ => {}
            }
        }
    }

    /// Declares the `var` names of a function, which belong to all of it.
    pub(super) fn hoist(&mut self, body: Node<'t>) {
        let mut pending = vec![body];
        while let Some(node) = pending.pop() {
            match node.kind() {
                "variable_declaration" => self.declare_variables(node),
                "expression_statement" | "return_statement" | "throw_statement" => {}
                "statement_block" | "else_clause" | "switch_body" | "switch_case"
                | "switch_default" | "catch_clause" | "finally_clause" => {
                    pending.extend(named_children(node))
                }
                kind if kind.ends_with("_statement") => pending.extend(named_children(node)),
                _ => {}
            }
        }
    }

    /// Whether a local variable with this value is a symbol of its own. Outside of any symbol, as
    /// in a module wrapped in a function, an object with methods counts like one at the top.
    pub(super) fn defines_symbol(&self, value: Node<'t>) -> bool {
        let has_methods = || {
            named_children(value).into_iter().any(|member| {
                member.kind() == "method_definition"
                    || field(member, "value").is_some_and(is_function)
            })
        };
        is_function(value)
            || value.kind() == "class"
            || (value.kind() == "object" && self.scopes.context().symbol.is_none() && has_methods())
    }

    fn declare_variables(&mut self, declaration: Node<'t>) {
        let unknown = self.scopes.unknown;
        for declarator in named_children(declaration) {
            let Some(name) = field(declarator, "name") else {
                continue;
            };
            let value =
                field(declarator, "value").map(|value| self.unwrapped(value, &mut Vec::new()));
            let is_symbol = value.is_some_and(|value| {
                self.defines_symbol(value) || self.module_source(value).is_some()
            });
            for leaf in self.pattern(name, unknown).leaves {
                let name = self.text(leaf.node);
                if is_symbol {
                    self.scopes.declare(name, Binding::Symbol);
                } else {
                    // `var` may repeat a parameter, which keeps its type.
                    self.scopes.declare_if_new(name, Binding::Local(unknown));
                }
            }
        }
    }
}
