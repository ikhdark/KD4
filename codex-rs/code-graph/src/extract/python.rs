//! Walks Python syntax trees and hands each construct to the part that reads it.

use std::collections::HashSet;

use tree_sitter::Node;

use super::tree;
use super::tree::field;
use super::tree::lexical::Binding;
use super::tree::lexical::Context;
use super::tree::lexical::Scopes;
use super::tree::named_children;
use crate::facts::ExprId;
use crate::facts::FactsBuilder;
use crate::facts::NameId;
use crate::facts::ReferenceKind;
use crate::facts::SymbolId;

mod bindings;
mod definitions;
mod expressions;
mod imports;

pub(super) fn extract(root: Node<'_>, source: &str, builder: &mut FactsBuilder) {
    let mut walker = Walker {
        scopes: Scopes::new(source, builder),
        steps: vec![Step::Visit(root)],
        variables: HashSet::new(),
        fields: HashSet::new(),
        enums: HashSet::new(),
    };
    walker.run();
}

/// Work still to do, the next step last. An explicit stack keeps deep nesting off the call stack.
enum Step<'t> {
    Visit(Node<'t>),
    /// A node in a type position.
    Type(Node<'t>),
    /// The body of a function, whose locals are not visible in its decorators and defaults.
    Body {
        function: Node<'t>,
        has_receiver: bool,
    },
    /// Gives a target its new type, once the value it replaces has been read.
    Assign {
        target: Node<'t>,
        value: ExprId,
        statement: Node<'t>,
    },
    /// Ends the scope that was entered when this step was queued.
    Leave,
}

/// Where a statement stands, which decides what an assignment in it defines.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Module,
    Class,
    Function,
}

struct Walker<'t, 's, 'b> {
    scopes: Scopes<'s, 'b>,
    steps: Vec<Step<'t>>,
    /// Module variables defined so far. Later assignments only write them.
    variables: HashSet<NameId>,
    /// The same for the fields of each class.
    fields: HashSet<(SymbolId, NameId)>,
    /// Classes whose assignments are enum members.
    enums: HashSet<SymbolId>,
}

impl<'t, 's> Walker<'t, 's, '_> {
    fn run(&mut self) {
        while let Some(step) = self.steps.pop() {
            match step {
                Step::Visit(node) => self.visit(node),
                Step::Type(node) => self.type_position(node),
                Step::Body {
                    function,
                    has_receiver,
                } => self.function_body(function, has_receiver),
                Step::Assign {
                    target,
                    value,
                    statement,
                } => self.assign(target, value, statement),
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

    fn queue_type(&mut self, node: Option<Node<'t>>) {
        self.steps.extend(node.map(Step::Type));
    }

    /// Enters a scope that ends once everything queued after this call has been read.
    fn enter(&mut self, context: Context) {
        self.scopes.enter(context);
        self.steps.push(Step::Leave);
    }

    fn level(&self) -> Level {
        let context = self.scopes.context();
        if !context.local {
            Level::Module
        } else if context.owner_symbol.is_some() && context.symbol == context.owner_symbol {
            Level::Class
        } else {
            Level::Function
        }
    }

    fn visit(&mut self, node: Node<'t>) {
        match node.kind() {
            "comment" => self.scopes.comment(node),
            "import_statement" => self.import_statement(node),
            "import_from_statement" => self.import_from(node),
            "future_import_statement" | "global_statement" | "nonlocal_statement" => {}
            "function_definition" => self.define_function(node, node),
            "class_definition" => self.define_class(node, node),
            "decorated_definition" => match field(node, "definition") {
                Some(definition) if definition.kind() == "class_definition" => {
                    self.define_class(definition, node)
                }
                Some(definition) => self.define_function(definition, node),
                None => self.queue_children(node),
            },
            "type_alias_statement" => self.define_type_alias(node),
            "assignment" => self.assignment(node),
            "augmented_assignment" => {
                self.queue(field(node, "right"));
                if let Some(left) = field(node, "left") {
                    self.write(left);
                }
            }
            "named_expression" => {
                self.queue(field(node, "value"));
                if let Some((name, value)) = field(node, "name").zip(field(node, "value")) {
                    let value = self.type_of(value);
                    self.bind_local(name, value);
                }
            }
            "for_statement" => {
                for part in ["alternative", "body", "right"] {
                    self.queue(field(node, part));
                }
                if let Some(left) = field(node, "left") {
                    self.bind_local(left, self.scopes.unknown);
                }
            }
            "except_clause" => self.except_clause(node),
            "as_pattern" => {
                let value = node.named_child(0);
                self.queue(value);
                if let Some((value, alias)) =
                    value.zip(field(node, "alias").or_else(|| node.named_child(1)))
                {
                    let value = self.type_of(value);
                    self.bind_local(alias, value);
                }
            }
            "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression" => {
                self.comprehension(node);
            }
            "for_in_clause" => self.queue(field(node, "right")),
            "lambda" => {
                self.enter(Context {
                    local: true,
                    ..self.scopes.context()
                });
                self.declare_parameters(node, None);
                self.queue(field(node, "body"));
                self.queue(field(node, "parameters"));
            }
            "typed_parameter" | "typed_default_parameter" | "default_parameter" => {
                self.queue(field(node, "value"));
                self.queue_type(field(node, "type"));
            }
            "parameters" | "lambda_parameters" => {
                let mut children = named_children(node);
                children.retain(|child| child.kind().ends_with("_parameter"));
                self.queue_all(children);
            }
            "call" => self.call(node),
            "decorator" => self.decorator(node),
            "attribute" => self.attribute(node, ReferenceKind::Field, None),
            "identifier" => self.refer_bare(node, ReferenceKind::Value, None),
            "keyword_argument" => self.queue(field(node, "value")),
            "case_pattern" => self.case_pattern(node),
            "type" => self.type_position(node),
            _ => self.queue_children(node),
        }
    }

    fn except_clause(&mut self, node: Node<'t>) {
        let mut children = named_children(node);
        if let Some(caught) = children
            .first()
            .copied()
            .filter(|caught| caught.kind() == "as_pattern")
            && let Some((class, alias)) = caught.named_child(0).zip(field(caught, "alias"))
        {
            children.remove(0);
            self.queue_all(children);
            self.queue(Some(class));
            let value = match self.path(class) {
                Some(path) => self.scopes.written(&path),
                None => self.scopes.unknown,
            };
            self.bind_local(alias, value);
            return;
        }
        self.queue_all(children);
    }

    fn comprehension(&mut self, node: Node<'t>) {
        self.enter(Context {
            local: true,
            ..self.scopes.context()
        });
        let children = named_children(node);
        for clause in &children {
            if clause.kind() == "for_in_clause"
                && let Some(left) = field(*clause, "left")
            {
                for (name, _) in self.targets(left, self.scopes.unknown) {
                    if name.kind() == "identifier" {
                        let name = self.text(name);
                        self.scopes
                            .declare(name, Binding::Local(self.scopes.unknown));
                    }
                }
            }
        }
        self.queue_all(children);
    }

    /// Reads the classes and constants that a `case` compares with. Its captures are locals.
    fn case_pattern(&mut self, node: Node<'t>) {
        let names = bindings::case_names(node);
        for class in names.classes {
            self.refer_path(class, self.text(class), ReferenceKind::Type, None);
        }
        for value in names.values {
            self.refer_path(value, self.text(value), ReferenceKind::Value, None);
        }
        for capture in names.captures {
            let name = self.text(capture);
            self.scopes
                .declare_if_new(name, Binding::Local(self.scopes.unknown));
        }
    }
}
