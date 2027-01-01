//! Turns PowerShell functions, classes and enums into symbols.

use tree_sitter::Node;

use super::Step;
use super::Walker;
use crate::extract::tree::field;
use crate::extract::tree::lexical::Context;
use crate::extract::tree::lexical::Definition;
use crate::extract::tree::lexical::Target;
use crate::extract::tree::named_children;
use crate::facts::NameId;
use crate::facts::ReferenceKind;
use crate::facts::SymbolKind;
use crate::facts::Visibility;

fn child<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    named_children(node)
        .into_iter()
        .find(|part| part.kind() == kind)
}

impl<'t, 's> Walker<'t, 's, '_> {
    pub(super) fn define_function(&mut self, node: Node<'t>) {
        let Some(name_node) = child(node, "function_name") else {
            return self.queue_children(node);
        };
        let written = self.text(name_node);
        // `function script:Name` chooses a scope, not another name.
        let name = written.rsplit_once(':').map_or(written, |(_, name)| name);
        let body = child(node, "script_block");
        let parameters = body.and_then(|body| child(body, "param_block"));
        // Help can stand inside the function as well as above it.
        let help = body.and_then(|body| child(body, "comment"));
        let help = help.map(|help| help.byte_range()).filter(|help| {
            self.scopes
                .source
                .get(help.clone())
                .is_some_and(|text| text.starts_with("<#"))
        });
        let help = help.map(|help| self.scopes.comment_text(help));
        let mut definition = Definition::new(name, name_node, SymbolKind::Function, node);
        definition.visibility = Visibility::Public;
        // The parameters inside the body belong to the declaration.
        definition.signature.end = match (parameters, body) {
            (Some(parameters), _) => parameters.end_byte(),
            (None, Some(body)) => self.before_brace(node.start_byte(), body.start_byte()),
            (None, None) => node.end_byte(),
        };
        definition.value_type = parameters.and_then(|parameters| self.output_type(parameters));
        definition.doc = help.as_deref();
        let symbol = Some(self.scopes.define(definition));
        self.enter(Context {
            symbol,
            owner: None,
            local: true,
            ..self.scopes.context()
        });
        self.queue_all(
            named_children(node)
                .into_iter()
                .filter(|part| *part != name_node)
                .collect(),
        );
    }

    fn before_brace(&self, start: usize, end: usize) -> usize {
        let text = self.scopes.source.get(start..end).unwrap_or_default();
        start
            + text
                .trim_end_matches(|ch: char| ch == '{' || ch.is_whitespace())
                .len()
    }

    /// The type of `[OutputType([Type])]`.
    fn output_type(&mut self, parameters: Node<'t>) -> Option<NameId> {
        let attributes = named_children(child(parameters, "attribute_list")?);
        let output = attributes.into_iter().find(|attribute| {
            child(*attribute, "attribute_name")
                .is_some_and(|name| self.text(name).eq_ignore_ascii_case("OutputType"))
        })?;
        let text = self.text(child(output, "attribute_arguments")?);
        let class = text
            .trim_matches(['(', ')', ' '])
            .strip_prefix('[')?
            .strip_suffix(']')?;
        Some(self.scopes.intern_line(class))
    }

    pub(super) fn define_class(&mut self, node: Node<'t>) {
        let parts = named_children(node);
        let names: Vec<Node<'t>> = parts
            .iter()
            .copied()
            .filter(|part| part.kind() == "simple_name")
            .collect();
        let Some((name_node, bases)) = names.split_first() else {
            return self.queue_children(node);
        };
        let name = self.text(*name_node);
        let mut definition = Definition::new(name, *name_node, SymbolKind::Class, node);
        definition.visibility = Visibility::Public;
        definition.signature.end = names.last().unwrap_or(name_node).end_byte();
        let owner = self.scopes.builder.intern(name);
        let base = bases
            .first()
            .map(|base| self.scopes.builder.intern(self.text(*base)));
        let symbol = Some(self.scopes.define(definition));
        self.enter(Context {
            symbol,
            owner: Some(owner),
            owner_symbol: symbol,
            base,
            local: true,
            ..self.scopes.context()
        });
        for base in bases {
            self.scopes.refer(
                *base,
                self.text(*base),
                ReferenceKind::Implement,
                Target::Bare,
                None,
            );
        }
        self.queue_all(
            parts
                .into_iter()
                .filter(|part| part.kind() != "simple_name")
                .collect(),
        );
    }

    pub(super) fn define_method(&mut self, node: Node<'t>) {
        let Some(name_node) = child(node, "simple_name") else {
            return self.queue_children(node);
        };
        let name = self.text(name_node);
        let context = self.scopes.context();
        let mut definition = self.member_definition(node, name, name_node, SymbolKind::Method);
        let is_constructor = context.owner.is_some_and(|owner| {
            self.scopes
                .builder
                .facts
                .name(owner)
                .eq_ignore_ascii_case(name)
        });
        definition.entry = is_constructor || name.eq_ignore_ascii_case("ToString");
        if let Some(body) = child(node, "script_block") {
            definition.signature.end = self.before_brace(node.start_byte(), body.start_byte());
        }
        let symbol = Some(self.scopes.define(definition));
        self.enter(Context {
            symbol,
            constructor: is_constructor,
            ..context
        });
        self.queue_children(node);
    }

    pub(super) fn define_property(&mut self, node: Node<'t>) {
        let Some(name_node) = child(node, "variable") else {
            return self.queue_children(node);
        };
        let name = self.variable(name_node).name;
        let definition = self.member_definition(node, name, name_node, SymbolKind::Field);
        self.scopes.define(definition);
        let parts = named_children(node)
            .into_iter()
            .filter(|part| *part != name_node)
            .rev();
        self.steps.extend(parts.map(Step::Visit));
    }

    /// What methods and properties have in common: an owner, a written type and `static`.
    fn member_definition<'n>(
        &mut self,
        node: Node<'t>,
        name: &'n str,
        name_node: Node<'t>,
        kind: SymbolKind,
    ) -> Definition<'t, 'n> {
        let mut definition = Definition::new(name, name_node, kind, node);
        definition.owner = self.scopes.context().owner;
        definition.visibility = Visibility::Public;
        definition.takes_receiver = kind == SymbolKind::Method;
        for part in named_children(node) {
            if part == name_node {
                break;
            }
            let literal = if part.kind() == "attribute" {
                part.named_child(0)
            } else {
                Some(part)
            };
            if let Some(literal) = literal.filter(|literal| literal.kind() == "type_literal") {
                definition.value_type = Some(self.scopes.intern_line(self.type_text(literal)));
            }
            if part.kind() == "class_attribute" && self.text(part).eq_ignore_ascii_case("static") {
                definition.takes_receiver = false;
            }
        }
        definition
    }

    pub(super) fn define_enum(&mut self, node: Node<'t>) {
        let Some(name_node) = child(node, "simple_name") else {
            return self.queue_children(node);
        };
        let name = self.text(name_node);
        let mut definition = Definition::new(name, name_node, SymbolKind::Enum, node);
        definition.visibility = Visibility::Public;
        definition.signature.end = name_node.end_byte();
        let owner = Some(self.scopes.builder.intern(name));
        let symbol = Some(self.scopes.define(definition));
        self.enter(Context {
            symbol,
            local: true,
            ..self.scopes.context()
        });
        for member in named_children(node) {
            match member.kind() {
                "comment" => self.scopes.comment(member),
                "enum_member" => {
                    let Some(name) = field(member, "name").or_else(|| member.named_child(0)) else {
                        continue;
                    };
                    let text = self.text(name);
                    self.scopes.define(Definition {
                        owner,
                        visibility: Visibility::Public,
                        ..Definition::new(text, name, SymbolKind::Variant, member)
                    });
                }
                _ => {}
            }
        }
    }
}
