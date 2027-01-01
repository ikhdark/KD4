//! Walks JavaScript and TypeScript syntax trees and hands each construct to the part that reads it.

use std::collections::HashMap;
use std::collections::HashSet;

use tree_sitter::Node;

use super::tree;
use super::tree::field;
use super::tree::lexical::Binding;
use super::tree::lexical::Context;
use super::tree::lexical::Scopes;
use super::tree::named_children;
use crate::facts::FactsBuilder;
use crate::facts::NameId;
use crate::facts::ReferenceKind;
use crate::facts::SymbolId;
use crate::facts::SymbolKind;
use crate::facts::Visibility;

mod bindings;
mod declarations;
mod expressions;
mod members;
mod modules;

pub(super) fn extract(root: Node<'_>, source: &str, builder: &mut FactsBuilder) {
    let mut walker = Walker {
        scopes: Scopes::new(source, builder),
        steps: vec![Step::Visit(root)],
        fields: HashSet::new(),
        exported_names: HashSet::new(),
        restricted: HashSet::new(),
        objects: HashMap::new(),
    };
    walker.run();
    walker.publish();
}

/// Work still to do, the next step last. An explicit stack keeps deep nesting off the call stack.
enum Step<'t> {
    Visit(Node<'t>),
    /// Ends the scope that was entered when this step was queued.
    Leave,
    Variable(Variable<'t>),
    Member(Member<'t>),
    Exported(Exported<'t>),
}

/// One `name = value` of a declaration.
struct Variable<'t> {
    declarator: Node<'t>,
    /// The source that a symbol made from it covers.
    whole: Node<'t>,
    constant: bool,
    exported: bool,
}

/// A child of a class body, an interface body or an object literal whose owner has a name.
struct Member<'t> {
    node: Node<'t>,
    /// The first decorator, or the node itself.
    first: Node<'t>,
    owner: NameId,
}

/// `name: value` of an object that a module exports.
struct Exported<'t> {
    node: Node<'t>,
    name: Node<'t>,
    value: Node<'t>,
}

struct Walker<'t, 's, 'b> {
    scopes: Scopes<'s, 'b>,
    steps: Vec<Step<'t>>,
    /// Owner and name of the fields known so far, since a constructor can add more.
    fields: HashSet<(NameId, NameId)>,
    /// Names that export lists and `exports` assignments make public.
    exported_names: HashSet<NameId>,
    /// Members marked `private` or `protected`.
    restricted: HashSet<SymbolId>,
    /// Object literals by the variable that holds them, for `module.exports = api`.
    objects: HashMap<&'s str, Node<'t>>,
}

impl<'t, 's> Walker<'t, 's, '_> {
    fn run(&mut self) {
        while let Some(step) = self.steps.pop() {
            match step {
                Step::Visit(node) => self.visit(node),
                Step::Leave => self.scopes.leave(),
                Step::Variable(variable) => self.variable(&variable),
                Step::Member(member) => self.member(&member),
                Step::Exported(exported) => self.exported_property(&exported),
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

    fn enter_block(&mut self) {
        let context = Context {
            local: true,
            ..self.scopes.context()
        };
        self.enter(context);
    }

    fn visit(&mut self, node: Node<'t>) {
        match node.kind() {
            "comment" => self.scopes.comment(node),
            "import_statement" => self.import_statement(node),
            "export_statement" => self.export_statement(node),
            "function_declaration"
            | "generator_function_declaration"
            | "function_signature"
            | "class_declaration"
            | "abstract_class_declaration"
            | "interface_declaration"
            | "type_alias_declaration"
            | "enum_declaration"
            | "internal_module"
            | "module"
            | "lexical_declaration"
            | "variable_declaration"
            | "ambient_declaration" => self.declaration(node, node, false),
            "class" => self.class_expression(node),
            "arrow_function" => {
                let context = Context {
                    local: true,
                    ..self.scopes.context()
                };
                self.enter_function(node, context);
            }
            "function_expression" | "generator_function" if field(node, "name").is_some() => {
                self.declaration(node, node, false);
            }
            "function_expression" | "generator_function" | "method_definition" => {
                let context = Context {
                    owner: None,
                    constructor: false,
                    local: true,
                    ..self.scopes.context()
                };
                self.enter_function(node, context);
            }
            "function_type"
            | "constructor_type"
            | "call_signature"
            | "construct_signature"
            | "method_signature"
            | "abstract_method_signature" => {
                let context = Context {
                    local: true,
                    ..self.scopes.context()
                };
                self.enter_function(node, context);
            }
            "statement_block" | "switch_case" | "switch_default" => {
                self.enter_block();
                let children = named_children(node);
                self.declare_lexical(&children);
                self.queue_all(children);
            }
            "for_statement" => {
                self.enter_block();
                if let Some(initializer) = field(node, "initializer") {
                    self.declare_lexical(&[initializer]);
                }
                self.queue_children(node);
            }
            "for_in_statement" => self.for_in(node),
            "catch_clause" => {
                self.enter_block();
                self.queue(field(node, "body"));
                if let Some(parameter) = field(node, "parameter") {
                    self.bind_pattern(parameter, self.scopes.unknown);
                }
                self.queue(field(node, "type"));
            }
            "call_expression" => self.call(node),
            "new_expression" => self.construct(node),
            "member_expression" => self.member_access(node, ReferenceKind::Field, None),
            "assignment_expression" => self.assignment(node),
            "augmented_assignment_expression" => {
                self.queue(field(node, "right"));
                if let Some(left) = field(node, "left") {
                    self.write(left);
                }
            }
            "update_expression" => {
                if let Some(argument) = field(node, "argument") {
                    self.write(argument);
                }
            }
            "identifier" | "shorthand_property_identifier" => {
                self.refer_bare(node, ReferenceKind::Value, None);
            }
            // Patterns of declarations are local by now or never queued, so this is an assignment.
            "shorthand_property_identifier_pattern" => self.write(node),
            "jsx_opening_element" | "jsx_self_closing_element" => self.jsx_element(node),
            "jsx_closing_element" => {}
            "decorator" => self.decorator(node),
            "required_parameter" | "optional_parameter" => {
                // Function parameters are declared by now, and labels of tuple types mean nothing.
                let value = field(node, "value");
                let mut children = named_children(node);
                children.retain(|child| {
                    !matches!(child.kind(), "identifier" | "rest_pattern") || value == Some(*child)
                });
                self.queue_all(children);
            }
            "type_identifier" => self.refer_bare(node, ReferenceKind::Type, None),
            "nested_type_identifier" => {
                self.type_name(node, ReferenceKind::Type);
            }
            "type_predicate" => self.queue(field(node, "type")),
            "index_signature" => {
                let name = field(node, "name");
                let mut children = named_children(node);
                children.retain(|child| Some(*child) != name);
                self.queue_all(children);
            }
            "mapped_type_clause" => {
                self.declare_type_name(field(node, "name"));
                self.queue_children(node);
            }
            "infer_type" => {
                self.declare_type_name(node.named_child(0));
                self.queue_children(node);
            }
            _ => self.queue_children(node),
        }
    }

    fn for_in(&mut self, node: Node<'t>) {
        self.enter_block();
        self.queue(field(node, "body"));
        self.queue(field(node, "right"));
        let Some(left) = field(node, "left") else {
            return;
        };
        if field(node, "kind").is_some() {
            self.bind_pattern(left, self.scopes.unknown);
        } else {
            self.write(left);
        }
    }

    fn declare_type_name(&mut self, name: Option<Node<'t>>) {
        if let Some(name) = name {
            let name = self.text(name);
            self.scopes
                .declare(name, Binding::Local(self.scopes.unknown));
        }
    }

    /// Applies the export lists, which can stand above or below what they name.
    fn publish(&mut self) {
        let facts = &mut self.scopes.builder.facts;
        let mut public_types = HashSet::new();
        for index in 0..facts.symbols.len() {
            let parent = facts.symbols[index]
                .parent
                .map(|parent| facts.symbols[parent as usize].kind);
            let symbol = &mut facts.symbols[index];
            if symbol.owner.is_some() || parent.is_some_and(|kind| kind != SymbolKind::Module) {
                continue;
            }
            if parent.is_none() && self.exported_names.contains(&symbol.name) {
                symbol.visibility = Visibility::Public;
            }
            if symbol.visibility == Visibility::Public {
                public_types.insert(symbol.name);
            }
        }
        for (index, symbol) in facts.symbols.iter_mut().enumerate() {
            if symbol
                .owner
                .is_some_and(|owner| public_types.contains(&owner))
                && !self.restricted.contains(&(index as SymbolId))
            {
                symbol.visibility = Visibility::Public;
            }
        }
        for import in &mut facts.imports {
            import.exported |= self.exported_names.contains(&import.alias);
        }
    }
}
