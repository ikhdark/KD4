//! Walks PowerShell syntax trees and hands each construct to the part that reads it.

use std::collections::HashMap;
use std::collections::HashSet;

use tree_sitter::Node;

use super::tree;
use super::tree::field;
use super::tree::lexical::Binding;
use super::tree::lexical::Context;
use super::tree::lexical::Scopes;
use super::tree::lexical::Target;
use super::tree::named_children;
use crate::facts::ExprId;
use crate::facts::FactsBuilder;
use crate::facts::ReferenceKind;
use crate::facts::SymbolId;

mod commands;
mod definitions;
mod expressions;
mod variables;

pub(super) fn extract(root: Node<'_>, source: &str, builder: &mut FactsBuilder) {
    let mut walker = Walker {
        scopes: Scopes::new(source, builder),
        steps: vec![Step::Visit(root)],
        script_names: variables::script_names(source),
        script_symbols: HashMap::new(),
        script_paths: HashMap::new(),
    };
    walker.run();
}

/// Work still to do, the next step last. An explicit stack keeps deep nesting off the call stack.
enum Step<'t> {
    Visit(Node<'t>),
    /// Gives a variable its new type, once the value it replaces has been read.
    Bind {
        name: String,
        value: ExprId,
    },
    /// Ends the scope that was entered when this step was queued.
    Leave,
}

struct Walker<'t, 's, 'b> {
    scopes: Scopes<'s, 'b>,
    steps: Vec<Step<'t>>,
    /// Lowercase names that the file reaches through `$script:` or `$global:`.
    script_names: HashSet<String>,
    /// The symbols of those names, once an assignment has defined them.
    script_symbols: HashMap<String, SymbolId>,
    /// Variables that hold the path of another script.
    script_paths: HashMap<String, String>,
}

impl<'t, 's> Walker<'t, 's, '_> {
    fn run(&mut self) {
        while let Some(step) = self.steps.pop() {
            match step {
                Step::Visit(node) => self.visit(node),
                Step::Bind { name, value } => self.scopes.declare(name, Binding::Local(value)),
                Step::Leave => self.scopes.leave(),
            }
        }
    }

    fn text(&self, node: Node<'_>) -> &'s str {
        tree::text(node, self.scopes.source)
    }

    fn queue(&mut self, node: Option<Node<'t>>) {
        self.steps.extend(node.map(Step::Visit));
    }

    /// Queues nodes so that the first one is read next.
    fn queue_all(&mut self, nodes: Vec<Node<'t>>) {
        self.steps.extend(nodes.into_iter().rev().map(Step::Visit));
    }

    fn queue_children(&mut self, node: Node<'t>) {
        if node.named_child_count() > 0 {
            self.queue_all(named_children(node));
        }
    }

    /// Enters a scope that ends once everything queued after this call has been read.
    fn enter(&mut self, context: Context) {
        self.scopes.enter(context);
        self.steps.push(Step::Leave);
    }

    fn visit(&mut self, node: Node<'t>) {
        let node = expressions::unwrapped(node);
        match node.kind() {
            "comment" => self.scopes.comment(node),
            "function_statement" => self.define_function(node),
            "class_statement" => self.define_class(node),
            "enum_statement" => self.define_enum(node),
            "class_method_definition" => self.define_method(node),
            "class_property_definition" => self.define_property(node),
            "script_parameter" | "class_method_parameter" => self.parameter(node),
            "assignment_expression" => self.assignment(node),
            "pre_increment_expression"
            | "pre_decrement_expression"
            | "post_increment_expression"
            | "post_decrement_expression" => {
                if let Some(target) = node.named_child(0) {
                    self.write(target);
                }
            }
            "foreach_statement" => {
                self.queue_children(node);
                let variable = named_children(node)
                    .into_iter()
                    .find(|part| part.kind() == "variable");
                if let Some(variable) = variable {
                    let name = self.variable(variable).key();
                    self.scopes
                        .declare(name, Binding::Local(self.scopes.unknown));
                }
            }
            "command" => self.command(node),
            "invokation_expression" => self.invocation(node),
            "member_access" => self.member_access(node, ReferenceKind::Field),
            "variable" => self.read_variable(node),
            "type_literal" => self.type_names(node, ReferenceKind::Type),
            "attribute" => self.attribute(node),
            _ => self.queue_children(node),
        }
    }

    /// `[Parameter(Mandatory)]`, or the type in front of a parameter.
    fn attribute(&mut self, node: Node<'t>) {
        for part in named_children(node).into_iter().rev() {
            if part.kind() == "attribute_name" {
                self.type_names(part, ReferenceKind::Macro);
            } else {
                self.queue(Some(part));
            }
        }
    }

    /// Refers to each type named inside brackets, such as both of `[List[Foo]]`.
    fn type_names(&mut self, node: Node<'t>, kind: ReferenceKind) {
        let mut pending = vec![node];
        while let Some(part) = pending.pop() {
            if part.kind() != "type_name" {
                pending.extend(named_children(part).into_iter().rev());
                continue;
            }
            let (target, name) = match self.text(part).rsplit_once('.') {
                Some((namespace, name)) => (Target::Path(namespace), name),
                None => (Target::Bare, self.text(part)),
            };
            self.scopes.refer(part, name, kind, target, None);
        }
    }

    /// The text between the brackets of a type.
    fn type_text(&self, literal: Node<'t>) -> &'s str {
        let text = self.text(literal).trim();
        text.strip_prefix('[')
            .and_then(|text| text.strip_suffix(']'))
            .unwrap_or(text)
    }

    /// Declares a parameter with the last type written in front of it.
    fn parameter(&mut self, node: Node<'t>) {
        let mut value = self.scopes.unknown;
        for part in named_children(node) {
            match part.kind() {
                "type_literal" => value = self.scopes.written(self.type_text(part)),
                "attribute_list" => {
                    for attribute in named_children(part) {
                        if let Some(literal) = attribute
                            .named_child(0)
                            .filter(|part| part.kind() == "type_literal")
                        {
                            value = self.scopes.written(self.type_text(literal));
                        }
                    }
                }
                "variable" => {
                    let name = self.variable(part).key();
                    self.scopes.declare(name, Binding::Local(value));
                }
                _ => {}
            }
        }
        self.queue_children(node);
    }

    fn assignment(&mut self, node: Node<'t>) {
        let Some(left) = node.named_child(0) else {
            return;
        };
        let value = field(node, "value");
        let (target, cast) = expressions::without_cast(expressions::unwrapped(left));
        let known = match (cast, value) {
            (Some(literal), _) => self.scopes.written(self.type_text(literal)),
            (None, Some(value)) => self.type_of(value),
            (None, None) => self.scopes.unknown,
        };
        if target.kind() == "variable" {
            self.assign_variable(node, target, known, value);
        } else {
            self.queue(value);
            self.write(target);
        }
        self.queue(cast);
    }

    /// Something that is assigned to without defining it.
    fn write(&mut self, target: Node<'t>) {
        let (target, _) = expressions::without_cast(expressions::unwrapped(target));
        match target.kind() {
            "variable" => {
                let variable = self.variable(target);
                if variable.is_script() {
                    self.scopes.refer(
                        target,
                        variable.name,
                        ReferenceKind::Write,
                        Target::Bare,
                        None,
                    );
                }
            }
            "member_access" => self.member_access(target, ReferenceKind::Write),
            // `$a, $b = ..`
            "array_literal_expression" => {
                for part in named_children(target) {
                    let part = expressions::unwrapped(part);
                    if part.kind() == "variable" {
                        let name = self.variable(part).key();
                        self.scopes
                            .declare(name, Binding::Local(self.scopes.unknown));
                    }
                }
                self.queue_children(target);
            }
            _ => self.queue(Some(target)),
        }
    }
}
