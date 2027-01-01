//! Turns the members of JavaScript classes, interfaces and object literals into symbols.

use std::borrow::Cow;

use tree_sitter::Node;

use super::Member;
use super::Step;
use super::Walker;
use super::bindings::is_function;
use super::modules::unquoted;
use crate::extract::tree::field;
use crate::extract::tree::lexical::Definition;
use crate::extract::tree::named_children;
use crate::facts::NameId;
use crate::facts::SymbolKind;

/// Called by the language itself.
const LIFECYCLE_METHODS: [&str; 3] = ["constructor", "toString", "toJSON"];

#[derive(Default)]
struct Modifiers {
    is_static: bool,
    restricted: bool,
}

impl<'t, 's> Walker<'t, 's, '_> {
    pub(super) fn class_members(&mut self, body: Node<'t>, owner: NameId) {
        let members = named_children(body);
        for member in &members {
            if let Some(name) = member_name_node(*member) {
                let name = self.member_name(name);
                let name = self.scopes.builder.intern(&name);
                self.fields.insert((owner, name));
            }
        }
        self.queue_members(members, owner);
    }

    pub(super) fn object_members(&mut self, object: Node<'t>, owner: NameId) {
        let mut members = named_children(object);
        // Only functions become members. Other properties are part of the value.
        members.reverse();
        for member in members {
            let value = field(member, "value").map(|value| self.unwrapped(value, &mut Vec::new()));
            let step = if member.kind() == "method_definition" || value.is_some_and(is_function) {
                Step::Member(Member {
                    node: member,
                    first: member,
                    owner,
                })
            } else {
                Step::Visit(member)
            };
            self.steps.push(step);
        }
    }

    fn queue_members(&mut self, members: Vec<Node<'t>>, owner: NameId) {
        let mut steps = Vec::with_capacity(members.len());
        let mut decorators = None;
        for node in members {
            match node.kind() {
                "decorator" => {
                    decorators = decorators.or(Some(node));
                    steps.push(Step::Visit(node));
                }
                "comment" => steps.push(Step::Visit(node)),
                _ => {
                    let first = decorators.take().unwrap_or(node);
                    steps.push(Step::Member(Member { node, first, owner }));
                }
            }
        }
        self.steps.extend(steps.into_iter().rev());
    }

    fn member_name(&self, name: Node<'t>) -> Cow<'s, str> {
        let text = self.text(name);
        match name.kind() {
            "string" => Cow::Borrowed(unquoted(text)),
            "computed_property_name" => match name.named_child(0) {
                Some(literal) if literal.kind() == "string" => {
                    Cow::Borrowed(unquoted(self.text(literal)))
                }
                _ => Cow::Owned(self.scopes.snippet(text, 80).into_string()),
            },
            _ => Cow::Borrowed(text),
        }
    }

    pub(super) fn member(&mut self, member: &Member<'t>) {
        let Member { node, first, owner } = *member;
        let Some(name_node) = member_name_node(node) else {
            return self.queue(Some(node));
        };
        let name = self.member_name(name_node);
        let modifiers = self.modifiers(node, name_node);
        let value = field(node, "value").map(|value| self.unwrapped(value, &mut Vec::new()));
        let is_method = match node.kind() {
            "method_definition" | "method_signature" | "abstract_method_signature" => true,
            _ => value.is_some_and(is_function),
        };
        let next_symbol = self.scopes.builder.facts.symbols.len() as u32;
        if modifiers.restricted {
            self.restricted.insert(next_symbol);
        }
        let mut definition = Definition::new(&name, name_node, SymbolKind::Field, node);
        definition.first = first;
        definition.owner = Some(owner);
        if !is_method {
            let annotation = field(node, "type");
            let known = match (annotation, field(node, "value")) {
                (Some(annotation), _) => self.written_type(annotation),
                (None, Some(value)) => self.type_of(value),
                (None, None) => self.scopes.unknown,
            };
            definition.value_type = self.scopes.written_name(known);
            self.scopes.define(definition);
            self.queue(field(node, "value"));
            self.queue(annotation);
            self.queue(Some(name_node).filter(|name| name.kind() == "computed_property_name"));
            return;
        }
        definition.kind = SymbolKind::Method;
        definition.takes_receiver = !modifiers.is_static;
        // A computed name such as `[Symbol.iterator]` belongs to a protocol of the language.
        definition.entry =
            LIFECYCLE_METHODS.contains(&definition.name) || definition.name.starts_with('[');
        let function = value
            .filter(|_| node.kind() != "method_definition")
            .unwrap_or(node);
        self.define_function(function, definition);
        if &*name == "constructor" {
            self.parameter_properties(node, owner);
        }
        self.queue_all(
            named_children(node)
                .into_iter()
                .filter(|child| child.kind() == "decorator")
                .collect(),
        );
    }

    /// Modifiers stand before the name.
    fn modifiers(&self, node: Node<'t>, name: Node<'t>) -> Modifiers {
        let mut found = Modifiers {
            restricted: name.kind() == "private_property_identifier",
            ..Modifiers::default()
        };
        let mut cursor = node.walk();
        for part in node.children(&mut cursor).take_while(|part| *part != name) {
            match part.kind() {
                "static" => found.is_static = true,
                "accessibility_modifier" => found.restricted |= self.text(part) != "public",
                _ => {}
            }
        }
        found
    }

    /// `constructor(private store: Store)` declares a field as well.
    fn parameter_properties(&mut self, constructor: Node<'t>, owner: NameId) {
        for parameter in field(constructor, "parameters")
            .map(named_children)
            .unwrap_or_default()
        {
            let Some(pattern) =
                field(parameter, "pattern").filter(|pattern| pattern.kind() == "identifier")
            else {
                continue;
            };
            let mut cursor = parameter.walk();
            let mut is_property = false;
            let mut restricted = false;
            for part in parameter
                .children(&mut cursor)
                .take_while(|part| *part != pattern)
            {
                match part.kind() {
                    "accessibility_modifier" => {
                        is_property = true;
                        restricted = self.text(part) != "public";
                    }
                    "readonly" | "override_modifier" => is_property = true,
                    _ => {}
                }
            }
            if is_property {
                let value_type =
                    field(parameter, "type").map(|annotation| self.written_type(annotation));
                let symbol =
                    self.add_field(parameter, pattern, self.text(pattern), owner, value_type);
                if restricted {
                    self.restricted.insert(symbol);
                }
            }
        }
    }

    fn add_field(
        &mut self,
        whole: Node<'t>,
        name_node: Node<'t>,
        name: &str,
        owner: NameId,
        known: Option<u32>,
    ) -> u32 {
        let name_id = self.scopes.builder.intern(name);
        self.fields.insert((owner, name_id));
        self.scopes.define(Definition {
            parent: self.scopes.context().owner_symbol,
            owner: Some(owner),
            value_type: known.and_then(|known| self.scopes.written_name(known)),
            ..Definition::new(name, name_node, SymbolKind::Field, whole)
        })
    }

    /// Assignments that add a member: `this.name = ..` in a constructor, `Type.prototype.name = ..`
    /// and `Type.prototype = { .. }`.
    pub(super) fn member_definition(
        &mut self,
        node: Node<'t>,
        left: Node<'t>,
        right: Node<'t>,
    ) -> bool {
        let Some((object, property)) = field(left, "object").zip(field(left, "property")) else {
            return false;
        };
        let name = self.text(property);
        if object.kind() == "this" {
            let context = self.scopes.context();
            let Some(owner) = context.owner.filter(|_| context.constructor) else {
                return false;
            };
            let name_id = self.scopes.builder.intern(name);
            if self.fields.contains(&(owner, name_id)) {
                return false;
            }
            if is_function(right) {
                self.fields.insert((owner, name_id));
                self.define_function(
                    right,
                    Definition {
                        parent: context.owner_symbol,
                        owner: Some(owner),
                        takes_receiver: true,
                        ..Definition::new(name, property, SymbolKind::Method, node)
                    },
                );
            } else {
                let known = self.type_of(right);
                self.add_field(node, property, name, owner, Some(known));
                self.queue(Some(right));
            }
            return true;
        }
        if name == "prototype"
            && right.kind() == "object"
            && let Some(owner) = self.path(object)
        {
            let owner = self.scopes.builder.intern(&owner);
            self.object_members(right, owner);
            return true;
        }
        let owner = self.path(object).filter(|_| is_function(right));
        let Some(owner) = owner
            .as_ref()
            .and_then(|path| path.strip_suffix(".prototype"))
        else {
            return false;
        };
        let owner = self.scopes.builder.intern(owner);
        self.define_function(
            right,
            Definition {
                owner: Some(owner),
                takes_receiver: true,
                ..Definition::new(name, property, SymbolKind::Method, node)
            },
        );
        true
    }
}

fn member_name_node(member: Node<'_>) -> Option<Node<'_>> {
    match member.kind() {
        "method_definition"
        | "method_signature"
        | "abstract_method_signature"
        | "public_field_definition"
        | "property_signature" => field(member, "name"),
        "field_definition" => field(member, "property"),
        "pair" => field(member, "key"),
        _ => None,
    }
}
