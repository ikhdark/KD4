//! Owns reading the facts of one Rust source from its syntax tree.

use std::collections::HashMap;
use std::collections::HashSet;

use tree_sitter::Node;
use tree_sitter::Parser;

use crate::attributes::Attributes;
use crate::attributes::Derived;
use crate::attributes::derived;
use crate::facts::DefinedMacro;
use crate::facts::FILE_SCOPE;
use crate::facts::Facts;
use crate::facts::Field;
use crate::facts::FieldUse;
use crate::facts::Held;
use crate::facts::Import;
use crate::facts::Item;
use crate::facts::Literal;
use crate::facts::MacroCall;
use crate::facts::Match;
use crate::facts::ModuleDeclaration;
use crate::facts::Name;
use crate::facts::Path;
use crate::facts::Presence;
use crate::facts::Reference;
use crate::facts::Scope;
use crate::facts::SelfType;
use crate::facts::Shape;
use crate::facts::Variant;
use crate::facts::Visibility;

/// Deeper code is left unread, because the reader follows it on its own stack.
const MAX_DEPTH: usize = 400;
/// Nodes that hold items or statements, each of which was parsed for itself.
const CONTAINERS: &[&str] = &["block", "declaration_list", "source_file"];
/// Pointers without public fields of their own, whose fields are those of the value inside.
pub(crate) const POINTERS: &[&str] = &["Arc", "Box", "Rc"];
/// Words that begin an item.
pub(crate) const ITEM_WORDS: &[&str] = &[
    "const", "enum", "extern", "fn", "impl", "macro", "macro_rules", "mod", "static", "struct", "trait", "type", "union", "use",
];
/// Macros that stand for a value or an effect, and give the code around them no names. The workspace can
/// define others under these names, which the resolver looks at.
pub(crate) const VALUE_MACROS: &[&str] = &[
    "anyhow", "assert", "assert_eq", "assert_matches", "assert_ne", "bail", "compile_error", "concat", "dbg", "debug",
    "debug_assert", "debug_assert_eq", "debug_assert_ne", "debug_span", "ensure", "env", "eprint", "eprintln", "error",
    "error_span", "event", "format", "format_args", "include_bytes", "include_str", "info", "info_span", "join", "json",
    "matches", "panic", "pin", "print", "println", "select", "span", "stringify", "todo", "trace", "trace_span",
    "try_join", "unimplemented", "unreachable", "vec", "warn", "warn_span", "write", "writeln",
];
/// Macros in the place of an item that declare values only, never a macro or an implementation for a given type.
pub(crate) const STATIC_MACROS: &[&str] = &["compile_error", "const_assert", "task_local", "thread_local"];

pub(crate) fn read(source: &str) -> Facts {
    let mut parser = Parser::new();
    if parser.set_language(&tree_sitter_rust::LANGUAGE.into()).is_err() {
        return Facts::unreadable();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Facts::unreadable();
    };
    let mut reader = Reader {
        source, scope: FILE_SCOPE, is_certain: true, is_test: false, typed: Vec::new(), depth: 0, implementations: Vec::new(),
        dereferencing: vec!["Deref"], derives: Vec::new(),
        facts: Facts { scopes: vec![Scope::default()], ..Facts::default() },
    };
    reader.children(tree.root_node(), Place::Items);
    let Reader { implementations, dereferencing, derives, mut facts, .. } = reader;
    judge_derives(&mut facts, derives);
    let dereferenced = implementations.into_iter().filter(|(interface, _)| dereferencing.contains(interface));
    facts.dereferenced.extend(dereferenced.map(|(_, name)| name));
    facts
}

/// Derives of an item that only the imports of the whole file explain.
struct Derives<'a> {
    scope: u32,
    item: &'a str,
    derives: Vec<&'a str>,
}

fn judge_derives(facts: &mut Facts, items: Vec<Derives<'_>>) {
    let mut known = HashMap::new();
    for item in items {
        for derive in item.derives {
            let judged = *known.entry(derive).or_insert_with(|| {
                let imports = facts.scopes.iter().flat_map(|scope| &scope.imports);
                let named = imports.filter(|import| import.binding.as_deref() == Some(derive));
                // `::serde::Serialize` starts with an empty name.
                let crates = named.filter_map(|import| import.path.iter().map(|name| &**name).find(|name| !name.is_empty()));
                derived(derive, &crates.collect::<Vec<_>>())
            });
            if judged == Derived::Implementations {
                continue;
            }
            let scope = &mut facts.scopes[item.scope as usize];
            scope.is_open |= judged == Derived::Anything;
            for index in scope.by_name.get(item.item).into_iter().flatten() {
                scope.items[*index as usize].is_plain = false;
            }
        }
    }
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|char: char| !char.is_alphanumeric() && char != '_').filter(|word| !word.is_empty())
}

/// The macros that a text calls, by their last names.
fn called_macros(text: &str) -> Vec<Name> {
    let mut names = Vec::<Name>::new();
    for (at, _) in text.match_indices('!') {
        let is_call = text[at + 1..].trim_start().starts_with(['(', '[', '{']);
        let before = text[..at].trim_end();
        let name = &before[before.char_indices().rev().take_while(|(_, char)| char.is_alphanumeric() || *char == '_').last().map_or(before.len(), |(start, _)| start)..];
        if is_call && !name.is_empty() && !names.iter().any(|known| &**known == name) {
            names.push(name.into());
        }
    }
    names
}

/// What stands directly inside a node.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    /// Items that the module declares.
    Items,
    /// Statements among which are items.
    Block,
    /// Items of an `impl` or a trait, which are reached only through the type.
    Members,
    Code,
}

/// A parameter whose type is written, and which keeps its name in all of the function.
struct Typed<'a> {
    name: &'a str,
    held: Held,
    scope: u32,
    is_given_to_macro: bool,
}

struct Reader<'a> {
    source: &'a str,
    facts: Facts,
    scope: u32,
    is_certain: bool,
    /// The code around is for tests only.
    is_test: bool,
    /// The parameters of the function around.
    typed: Vec<Typed<'a>>,
    depth: usize,
    /// The last names of a trait and of the type that implements it.
    implementations: Vec<(&'a str, Name)>,
    /// What `Deref` is called in this file.
    dereferencing: Vec<&'a str>,
    derives: Vec<Derives<'a>>,
}

impl<'a> Reader<'a> {
    fn text(&self, node: Node<'_>) -> &'a str {
        let text = self.source.get(node.byte_range()).unwrap_or_default();
        text.strip_prefix("r#").unwrap_or(text)
    }

    fn here(&mut self) -> &mut Scope {
        &mut self.facts.scopes[self.scope as usize]
    }

    /// Visit what is inside a node, each with the attributes written before it.
    fn children(&mut self, node: Node<'_>, place: Place) {
        if self.depth == MAX_DEPTH {
            self.here().is_open = true;
            return;
        }
        self.depth += 1;
        // The attributes of these stand inside them, and apply to all of it.
        let owns_attributes = matches!(node.kind(), "match_arm" | "field_initializer" | "shorthand_field_initializer");
        let outer = (self.is_certain, self.is_test);
        // Around a place that could not be parsed, the rest of the statement can mean something else.
        self.is_certain &= CONTAINERS.contains(&node.kind()) || !node.has_error();
        let mut attributes = Attributes::default();
        for child in node.children(&mut node.walk()) {
            match child.kind() {
                "attribute_item" => attributes.add(self.text(child)),
                // It applies to everything that follows in this body.
                "inner_attribute_item" => {
                    let mut inner = Attributes::default();
                    inner.add(self.text(child));
                    self.is_certain &= !inner.is_conditional;
                    self.is_test |= inner.is_test;
                }
                "line_comment" | "block_comment" => {}
                _ if !child.is_named() => {}
                _ => {
                    let before = (self.is_certain, self.is_test);
                    self.is_test |= attributes.is_test;
                    self.is_certain &= !attributes.is_conditional && !attributes.is_rewritten();
                    self.visit(child, place, &attributes);
                    (self.is_certain, self.is_test) = before;
                    if !owns_attributes {
                        attributes = Attributes::default();
                    }
                }
            }
        }
        (self.is_certain, self.is_test) = outer;
        self.depth -= 1;
    }

    fn visit(&mut self, node: Node<'_>, place: Place, attributes: &Attributes<'a>) {
        let kind = node.kind();
        let is_declaring = matches!(place, Place::Items | Place::Block);
        if node.is_error() {
            // What was meant here is unknown, and so are the names it declares.
            self.here().is_open |= is_declaring;
            return;
        }
        // What a macro does with an item can declare names beside it.
        self.here().is_open |= is_declaring && attributes.is_rewritten();
        match kind {
            "use_declaration" => {
                if let Some(argument) = node.child_by_field_name("argument") {
                    let presence = self.presence(node, attributes);
                    self.import(argument, &[], presence);
                }
            }
            "mod_item" => self.module(node, attributes),
            "extern_crate_declaration" => {
                let name = node.child_by_field_name("alias").or_else(|| node.child_by_field_name("name"));
                if let Some(name) = name {
                    self.declare(name, node, Shape::Crate, place, attributes);
                }
            }
            "foreign_mod_item" => {
                if let Some(body) = node.child_by_field_name("body") {
                    self.children(body, place);
                }
            }
            "macro_definition" => self.macro_definition(node, place, attributes),
            "macro_invocation" | "expression_statement" if is_declaring => {
                self.statement(node, place);
                if kind == "macro_invocation" { self.invocation(node) } else { self.children(node, Place::Code) }
            }
            "macro_invocation" => self.invocation(node),
            "struct_item" | "union_item" | "enum_item" | "trait_item" | "type_item" | "function_item" | "function_signature_item"
            | "const_item" | "static_item" | "associated_type" => self.item(node, place, attributes),
            "impl_item" => self.implementation(node),
            "block" if self.has_items(node) => {
                let outer = self.enter(false);
                self.children(node, Place::Block);
                self.scope = outer;
            }
            "scoped_identifier" | "scoped_type_identifier" => self.path(node),
            "struct_expression" => {
                let list = node.child_by_field_name("body");
                self.literal(node, node.child_by_field_name("name"), list, false);
                self.children(node, Place::Code);
            }
            "struct_pattern" => {
                self.literal(node, node.child_by_field_name("type"), Some(node), true);
                self.children(node, Place::Code);
            }
            "call_expression" | "generic_function" => {
                let function = node.child_by_field_name("function").filter(|function| function.kind() == "field_expression");
                let Some(function) = function else {
                    return self.children(node, Place::Code);
                };
                // The last name of the chain is a method.
                self.field_use(function, true);
                for child in node.children(&mut node.walk()).filter(|child| child.is_named() && *child != function) {
                    self.visit(child, Place::Code, &Attributes::default());
                }
            }
            "field_expression" => self.field_use(node, false),
            "match_expression" => {
                self.coverage(node);
                self.children(node, Place::Code);
            }
            "token_tree" => self.tokens(node),
            _ => self.children(node, Place::Code),
        }
    }

    fn line(node: Node<'_>) -> u32 {
        node.start_position().row as u32 + 1
    }

    fn enter(&mut self, is_module: bool) -> u32 {
        let outer = self.scope;
        let index = self.facts.scopes.len() as u32;
        let around = self.facts.scope(outer);
        let scope = Scope {
            parent: Some(outer),
            module: if is_module { index } else { around.module },
            self_type: around.self_type.clone().filter(|_| !is_module),
            ..Scope::default()
        };
        self.facts.scopes.push(scope);
        self.scope = index;
        outer
    }

    fn presence(&self, node: Node<'_>, attributes: &Attributes<'_>) -> Presence {
        let modifier = node.children(&mut node.walk()).find(|child| child.kind() == "visibility_modifier");
        let text = modifier.map(|modifier| self.text(modifier).split_whitespace().collect::<String>());
        let visibility = match text.as_deref() {
            Some("pub") => Visibility::Public,
            Some("pub(crate)" | "crate") => Visibility::Crate,
            _ => Visibility::Private,
        };
        Presence { visibility, is_certain: self.is_certain && !attributes.is_absent_somewhere() }
    }

    fn declare(&mut self, name: Node<'_>, item: Node<'_>, shape: Shape, place: Place, attributes: &Attributes<'a>) {
        if place == Place::Members {
            return;
        }
        let item = Item {
            name: self.text(name).into(), shape, presence: self.presence(item, attributes),
            is_plain: !attributes.is_rewritten(),
            is_type: matches!(item.kind(), "struct_item" | "union_item" | "enum_item" | "trait_item" | "type_item"),
            mentions: if item.kind() == "trait_item" { Vec::new() } else { self.mentions(item) },
        };
        if !attributes.derives.is_empty() {
            self.derives.push(Derives { scope: self.scope, item: self.text(name), derives: attributes.derives.clone() });
        }
        self.here().declare(item);
    }

    /// The types that a struct, enum or alias is made of.
    fn mentions(&self, node: Node<'_>) -> Vec<Name> {
        let part = match node.kind() {
            "struct_item" | "union_item" | "enum_item" => node.child_by_field_name("body"),
            "type_item" => node.child_by_field_name("type"),
            "ordered_field_declaration_list" | "field_declaration_list" => Some(node),
            _ => None,
        };
        let mut found = Vec::<Name>::new();
        if part.is_some_and(|part| part.kind() == "enum_variant_list" && !has_child(part, "enum_variant")) {
            found.push("!".into());
        }
        let mut open = Vec::from_iter(part);
        while let Some(node) = open.pop() {
            let name = match node.kind() {
                "type_identifier" => self.text(node),
                // What a macro stands for is unknown, so it counts like a type without values.
                "never_type" | "macro_invocation" | "ERROR" => "!",
                "attribute_item" | "visibility_modifier" => continue,
                _ => {
                    open.extend(node.children(&mut node.walk()).filter(Node::is_named));
                    continue;
                }
            };
            if !found.iter().any(|known| &**known == name) {
                found.push(name.into());
            }
        }
        found
    }

    fn module(&mut self, node: Node<'_>, attributes: &Attributes<'a>) {
        let Some(name) = node.child_by_field_name("name") else {
            return;
        };
        let name = Name::from(self.text(name));
        let body = node.child_by_field_name("body").map(|body| {
            let outer = self.enter(true);
            let typed = std::mem::take(&mut self.typed);
            // An attribute macro can add names to the module.
            self.here().is_open = attributes.is_rewritten();
            self.children(body, Place::Items);
            self.typed = typed;
            std::mem::replace(&mut self.scope, outer)
        });
        let file = attributes.file.map(Name::from);
        let presence = Presence { is_certain: self.is_certain, ..self.presence(node, attributes) };
        let is_test = self.is_test;
        self.here().modules.push(ModuleDeclaration { name, line: Self::line(node), body, file, presence, is_test });
    }

    fn macro_definition(&mut self, node: Node<'_>, place: Place, attributes: &Attributes<'a>) {
        let Some(name) = node.child_by_field_name("name") else {
            return;
        };
        self.declare(name, node, Shape::Other, place, attributes);
        let name = Name::from(self.text(name));
        if attributes.is_exported {
            self.facts.macros.exported.push(name.clone());
        }
        // Its text starts with the words that define it.
        let text = self.text(node).split_once(&*name).map_or("", |(_, rules)| rules);
        self.facts.macros.defined.push(DefinedMacro {
            name, exports: text.contains("macro_export"), declares: words(text).any(|word| ITEM_WORDS.contains(&word)),
            words: words(text).map(Name::from).collect(), calls: called_macros(text),
        });
        self.given_types(text);
    }

    /// Remember the type names in the text of a macro.
    fn given_types(&mut self, text: &str) {
        for word in words(text).filter(|word| word.starts_with(char::is_uppercase)) {
            if !self.facts.macros.types.contains(word) {
                self.facts.macros.types.insert(word.into());
            }
        }
    }

    /// A macro that stands where items can stand.
    fn statement(&mut self, node: Node<'_>, place: Place) {
        let Some((call, name)) = self.called(node) else {
            return;
        };
        let is_item = place == Place::Items;
        if is_item {
            self.facts.macros.called_for_items.insert(name.into());
        }
        let is_value = VALUE_MACROS.contains(&name);
        if is_value && self.here().calls.iter().any(|known| &*known.name == name && known.is_item == is_item) {
            return;
        }
        let given = if is_value { HashSet::new() } else { words(self.text(call)).map(Name::from).collect() };
        self.here().calls.push(MacroCall { name: name.into(), words: given, is_item });
    }

    /// The macro that a statement calls, by its last name.
    fn called<'n>(&self, statement: Node<'n>) -> Option<(Node<'n>, &'a str)> {
        let call = if statement.kind() == "expression_statement" { statement.named_child(0)? } else { statement };
        let name = self.text(call.child_by_field_name("macro").filter(|_| call.kind() == "macro_invocation")?);
        Some((call, name.rsplit("::").next().unwrap_or(name).trim()))
    }

    fn item(&mut self, node: Node<'_>, place: Place, attributes: &Attributes<'a>) {
        let Some(name) = node.child_by_field_name("name") else {
            return;
        };
        let kind = node.kind();
        let generics = self.generic_names(node);
        let body = node.child_by_field_name("body");
        let shape = match (kind, body) {
            _ if attributes.is_rewritten() => Shape::Other,
            ("struct_item", Some(body)) if body.kind() == "field_declaration_list" => Shape::Fields(self.fields(body, &generics)),
            ("enum_item", Some(body)) => Shape::Enum(self.variants(body, &generics)),
            _ => Shape::Other,
        };
        if kind == "type_item" {
            let target = node.child_by_field_name("type").and_then(|target| self.type_path(target, &[]));
            let target = target.and_then(|target| target.path.last().cloned());
            self.facts.aliases.push((self.text(name).into(), target));
        }
        self.declare(name, node, shape, place, attributes);
        let outer = self.scope;
        if kind == "trait_item" || !generics.is_empty() {
            self.enter(false);
            self.generics(node);
        }
        if kind == "trait_item" {
            // A trait says nothing about the fields of `Self`.
            self.here().self_type = None;
        }
        let typed = (kind == "function_item").then(|| {
            let parameters = self.parameters(node);
            std::mem::replace(&mut self.typed, parameters)
        });
        for child in node.children(&mut node.walk()) {
            if child.is_named() && child != name {
                let is_list = child.kind() == "declaration_list";
                if is_list { self.children(child, Place::Members) } else { self.visit(child, Place::Code, &Attributes::default()) }
            }
        }
        if let Some(typed) = typed {
            self.typed = typed;
        }
        self.scope = outer;
    }

    fn implementation(&mut self, node: Node<'_>) {
        let owner = node.child_by_field_name("type");
        // A pointer has the fields of what it holds, but it is not that type.
        let path = owner.and_then(|owner| self.type_path(owner, &[])).filter(|held| !held.is_wrapped).map(|held| held.path);
        let interface = node.child_by_field_name("trait").map(|interface| self.text(interface));
        if let (Some(interface), Some(name)) = (interface, path.as_deref().and_then(<[Name]>::last)) {
            let interface = interface.split('<').next().unwrap_or(interface).trim();
            self.implementations.push((interface.rsplit("::").next().unwrap_or(interface), name.clone()));
        }
        let outer = self.enter(false);
        let scope = self.scope;
        self.here().self_type = path.map(|path| SelfType { path, scope });
        self.generics(node);
        for child in node.children(&mut node.walk()) {
            if child.kind() == "declaration_list" {
                self.children(child, Place::Members);
            } else if child.is_named() {
                self.visit(child, Place::Code, &Attributes::default());
            }
        }
        self.scope = outer;
    }

    fn generic_names(&self, node: Node<'_>) -> Vec<&'a str> {
        let Some(parameters) = node.child_by_field_name("type_parameters") else {
            return Vec::new();
        };
        parameters.children(&mut parameters.walk()).filter(|parameter| parameter.kind() != "lifetime_parameter")
            .filter_map(|parameter| parameter.child_by_field_name("name")).map(|name| self.text(name)).collect()
    }

    fn generics(&mut self, node: Node<'_>) {
        let line = Self::line(node);
        for name in self.generic_names(node) {
            self.here().declare(Item {
                name: name.into(), shape: Shape::Parameter, presence: Presence::default(), is_plain: false, is_type: true,
                mentions: Vec::new(),
            });
        }
    }

    fn fields(&self, list: Node<'_>, generics: &[&str]) -> Vec<Field> {
        let mut fields = Vec::new();
        let mut attributes = Attributes::default();
        for child in list.children(&mut list.walk()) {
            match child.kind() {
                "attribute_item" => attributes.add(self.text(child)),
                "field_declaration" => {
                    if let Some(name) = child.child_by_field_name("name") {
                        let held = child.child_by_field_name("type").and_then(|held| self.type_path(held, generics));
                        fields.push(Field { name: self.text(name).into(), is_conditional: attributes.is_absent_somewhere(), held });
                    }
                    attributes = Attributes::default();
                }
                _ => {}
            }
        }
        fields
    }

    fn variants(&self, list: Node<'_>, generics: &[&str]) -> Vec<Variant> {
        let mut variants = Vec::new();
        let mut attributes = Attributes::default();
        for child in list.children(&mut list.walk()) {
            match child.kind() {
                "attribute_item" => attributes.add(self.text(child)),
                "enum_variant" => {
                    if let Some(name) = child.child_by_field_name("name") {
                        let body = child.child_by_field_name("body");
                        let named = body.filter(|body| body.kind() == "field_declaration_list");
                        variants.push(Variant {
                            name: self.text(name).into(), is_conditional: attributes.is_absent_somewhere(),
                            mentions: body.map_or_else(Vec::new, |body| self.mentions(body)),
                            fields: named.map(|body| self.fields(body, generics)),
                        });
                    }
                    attributes = Attributes::default();
                }
                _ => {}
            }
        }
        variants
    }

    /// The names of a path, without its generic arguments. None if it does not start at a name.
    fn names(&self, node: Node<'_>) -> Option<Vec<Name>> {
        let mut names = Vec::new();
        let mut at = Some(node);
        while let Some(node) = at {
            at = match node.kind() {
                "identifier" | "type_identifier" | "crate" | "self" | "super" => {
                    names.push(self.text(node).into());
                    None
                }
                "scoped_identifier" | "scoped_type_identifier" => {
                    names.push(self.text(node.child_by_field_name("name")?).into());
                    let path = node.child_by_field_name("path");
                    if path.is_none() {
                        names.push(Name::from(""));
                    }
                    path
                }
                "generic_type" | "generic_type_with_turbofish" => Some(node.child_by_field_name("type")?),
                _ => return None,
            };
        }
        names.reverse();
        Some(names)
    }

    /// The struct whose fields a value of this type has, if the type names one.
    fn type_path(&self, node: Node<'_>, generics: &[&str]) -> Option<Held> {
        let (mut node, mut is_wrapped) = (node, false);
        loop {
            match node.kind() {
                "reference_type" => node = node.child_by_field_name("type")?,
                "generic_type" | "type_identifier" | "scoped_type_identifier" => {
                    let path = self.names(node)?;
                    if node.kind() == "generic_type" && path.last().is_some_and(|name| POINTERS.contains(&&**name)) {
                        is_wrapped = true;
                        node = node.child_by_field_name("type_arguments")?.named_child(0)?;
                        continue;
                    }
                    // Both stand for a type that is chosen elsewhere.
                    let first = path.first()?;
                    return (&**first != "Self" && !generics.contains(&&**first)).then(|| Held { path: path.into(), is_wrapped });
                }
                _ => return None,
            }
        }
    }

    fn import(&mut self, node: Node<'_>, prefix: &[Name], presence: Presence) {
        if self.depth == MAX_DEPTH {
            self.here().is_open = true;
            return;
        }
        let full = |reader: &Self, node| {
            let mut path = prefix.to_vec();
            path.extend(reader.names(node)?);
            Some(path)
        };
        match node.kind() {
            "use_list" => {
                self.depth += 1;
                for child in node.children(&mut node.walk()).filter(Node::is_named) {
                    self.import(child, prefix, presence);
                }
                self.depth -= 1;
            }
            "scoped_use_list" => {
                let path = match node.child_by_field_name("path") {
                    Some(path) => full(self, path),
                    None if prefix.is_empty() => Some(vec![Name::from("")]),
                    None => Some(prefix.to_vec()),
                };
                if let (Some(path), Some(list)) = (path, node.child_by_field_name("list")) {
                    self.import(list, &path, presence);
                }
            }
            "use_wildcard" => {
                let path = match node.named_child(0) {
                    Some(path) => full(self, path),
                    None => Some(prefix.to_vec()),
                };
                match path {
                    Some(path) => self.add_import(node, path, None, true, presence),
                    None => self.here().is_open = true,
                }
            }
            "use_as_clause" => {
                let alias = node.child_by_field_name("alias").map(|alias| self.text(alias));
                if let Some(path) = node.child_by_field_name("path").and_then(|path| full(self, path)) {
                    if path.last().is_some_and(|name| &**name == "Deref") {
                        self.dereferencing.extend(alias);
                        self.facts.has_renamed_deref |= presence.visibility != Visibility::Private;
                    }
                    if let Some(alias) = alias.filter(|alias| alias.starts_with(char::is_uppercase)) {
                        self.facts.aliases.push((alias.into(), path.last().cloned()));
                    }
                    self.add_import(node, path, alias.filter(|alias| *alias != "_").map(Name::from), false, presence);
                }
            }
            _ => {
                if let Some(path) = full(self, node) {
                    let binding = path.iter().rev().find(|name| &***name != "self").cloned();
                    self.add_import(node, path, binding, false, presence);
                }
            }
        }
    }

    fn add_import(&mut self, node: Node<'_>, mut path: Vec<Name>, binding: Option<Name>, is_glob: bool, presence: Presence) {
        // `use a::{self}` names `a` itself.
        if path.len() > 1 && path.last().is_some_and(|name| &**name == "self") {
            path.pop();
        }
        let path: Path = path.into();
        let (scope, line, is_certain, is_test) = (self.scope, Self::line(node), self.is_certain, self.is_test);
        self.facts.references.push(Reference { scope, line, path: path.clone(), is_import: true, is_certain, is_test });
        self.here().imports.push(Import { path, binding, is_glob, presence });
    }

    fn path(&mut self, node: Node<'_>) {
        if let Some(names) = self.names(node) {
            let (scope, line, is_certain, is_test) = (self.scope, Self::line(node), self.is_certain, self.is_test);
            self.facts.references.push(Reference { scope, line, path: names.into(), is_import: false, is_certain, is_test });
        }
        // Its generic arguments name types of their own.
        let mut rest = Some(node);
        while let Some(node) = rest {
            rest = node.child_by_field_name("path").or_else(|| node.child_by_field_name("type"));
            if let Some(arguments) = node.child_by_field_name("type_arguments") {
                self.children(arguments, Place::Code);
            } else if node.kind() == "bracketed_type" {
                self.children(node, Place::Code);
            }
        }
    }

    fn invocation(&mut self, node: Node<'_>) {
        // Wherever it stands, it can write an implementation for a type that it is given.
        if self.called(node).is_some_and(|(_, name)| !VALUE_MACROS.contains(&name)) {
            self.given_types(self.text(node));
        }
        if let Some(name) = node.child_by_field_name("macro").filter(|name| name.kind() == "scoped_identifier") {
            self.path(name);
        }
        for child in node.children(&mut node.walk()).filter(|child| child.kind() == "token_tree") {
            self.tokens(child);
        }
    }

    /// Paths in the input of a macro are worth knowing as uses. The macro can give them another meaning.
    fn tokens(&mut self, tree: Node<'_>) {
        if self.depth == MAX_DEPTH {
            return;
        }
        self.depth += 1;
        let mut path = Vec::<Name>::new();
        let mut line = 0;
        let mut joined = false;
        for child in tree.children(&mut tree.walk()) {
            match child.kind() {
                "identifier" | "crate" | "self" | "super" if joined || path.is_empty() => {
                    if path.is_empty() {
                        line = Self::line(child);
                    }
                    path.push(self.text(child).into());
                    joined = false;
                    continue;
                }
                "::" if !path.is_empty() && !joined => {
                    joined = true;
                    continue;
                }
                "token_tree" => self.tokens(child),
                _ => {}
            }
            self.macro_path(&mut path, line);
            joined = false;
            if matches!(child.kind(), "identifier" | "crate" | "self" | "super") {
                line = Self::line(child);
                path.push(self.text(child).into());
            }
        }
        self.macro_path(&mut path, line);
        self.depth -= 1;
    }

    fn macro_path(&mut self, path: &mut Vec<Name>, line: u32) {
        let path = std::mem::take(path);
        if path.len() > 1 {
            let (scope, is_test) = (self.scope, self.is_test);
            self.facts.references.push(Reference { scope, line, path: path.into(), is_import: false, is_certain: false, is_test });
        }
    }

    /// Record which fields a struct expression or pattern names.
    fn literal(&mut self, node: Node<'_>, name: Option<Node<'_>>, list: Option<Node<'_>>, is_pattern: bool) {
        let (Some(path), Some(list)) = (name.and_then(|name| self.names(name)), list) else {
            return;
        };
        if !self.is_certain || node.has_error() {
            return;
        }
        let mut fields = Vec::new();
        let mut is_complete = true;
        let mut has_attribute = false;
        for child in list.children(&mut list.walk()) {
            let field = match child.kind() {
                "field_initializer" => child.child_by_field_name("field"),
                "field_pattern" => child.child_by_field_name("name"),
                "shorthand_field_initializer" => child.children(&mut child.walk()).find(|child| child.kind() == "identifier"),
                "base_field_initializer" | "remaining_field_pattern" => {
                    is_complete = false;
                    None
                }
                "attribute_item" => {
                    (has_attribute, is_complete) = (true, false);
                    None
                }
                _ => None,
            };
            let Some(field) = field else {
                continue;
            };
            // Some builds can lack a field with an attribute, here and in the struct.
            if has_attribute || child.children(&mut child.walk()).any(|child| child.kind() == "attribute_item") {
                (has_attribute, is_complete) = (false, false);
                continue;
            }
            fields.push(self.text(field).into());
        }
        let (scope, line, is_test) = (self.scope, Self::line(node), self.is_test);
        self.facts.literals.push(Literal { scope, line, path: path.into(), fields, is_complete, is_pattern, is_test });
    }

    fn field_use(&mut self, node: Node<'_>, is_method: bool) {
        // The longest chain says everything that the shorter ones inside would.
        let (mut fields, mut start) = (Vec::new(), node);
        while start.kind() == "field_expression"
            && let (Some(field), Some(value)) = (start.child_by_field_name("field"), start.child_by_field_name("value"))
        {
            fields.push(field);
            start = value;
        }
        let owner = match start.kind() {
            "self" => self.facts.scope(self.scope).self_type.as_ref()
                .map(|owner| (Held { path: owner.path.clone(), is_wrapped: false }, owner.scope, false)),
            "identifier" => {
                let name = self.text(start);
                self.typed.iter().find(|typed| typed.name == name)
                    .map(|typed| (typed.held.clone(), typed.scope, typed.is_given_to_macro))
            }
            _ => None,
        };
        let Some((owner, scope, is_given_to_macro)) = owner else {
            return self.visit(start, Place::Code, &Attributes::default());
        };
        fields.reverse();
        if is_method {
            fields.pop();
        }
        let named = fields.iter().take_while(|field| field.kind() == "field_identifier");
        let fields = named.map(|field| Name::from(self.text(*field))).collect::<Vec<_>>();
        if self.is_certain && !fields.is_empty() {
            let is_test = self.is_test;
            self.facts.field_uses.push(FieldUse { scope, line: Self::line(node), owner, fields, is_given_to_macro, is_test });
        }
    }

    /// The parameters whose written type stays theirs, because nothing in the function takes the name again.
    fn parameters(&self, function: Node<'_>) -> Vec<Typed<'a>> {
        let (Some(parameters), Some(body)) = (function.child_by_field_name("parameters"), function.child_by_field_name("body")) else {
            return Vec::new();
        };
        let mut typed = Vec::new();
        let mut has_attribute = false;
        for parameter in parameters.children(&mut parameters.walk()).filter(Node::is_named) {
            if parameter.kind() == "attribute_item" {
                has_attribute = true;
                continue;
            }
            let pattern = parameter.child_by_field_name("pattern").filter(|pattern| pattern.kind() == "identifier");
            let held = parameter.child_by_field_name("type").and_then(|held| self.type_path(held, &[]));
            if let (Some(pattern), Some(held), false) = (pattern, held, std::mem::take(&mut has_attribute)) {
                typed.push(Typed { name: self.text(pattern), held, scope: self.scope, is_given_to_macro: false });
            }
        }
        if typed.is_empty() {
            return typed;
        }
        let mut taken = Taken::default();
        if !self.taken(body, false, 0, &mut taken) {
            return Vec::new();
        }
        typed.retain(|typed| !taken.names.contains(typed.name));
        for typed in &mut typed {
            typed.is_given_to_macro = taken.given.contains(typed.name);
        }
        typed
    }

    /// Collect the names that the code gives a new meaning. False if it is too deep to tell.
    fn taken(&self, node: Node<'_>, is_pattern: bool, depth: usize, names: &mut Taken<'a>) -> bool {
        if depth == MAX_DEPTH {
            return false;
        }
        match node.kind() {
            "identifier" | "shorthand_field_identifier" if is_pattern => {
                names.names.insert(self.text(node));
            }
            "const_item" | "static_item" | "function_item" => {
                names.names.extend(node.child_by_field_name("name").map(|name| self.text(name)));
            }
            "use_declaration" => {
                let text = self.text(node);
                names.names.extend(words(text));
                // A glob can bring in any name.
                return !text.contains('*');
            }
            "macro_invocation" => {
                // A macro can take a name that it is given, unless it is known to stand for a value.
                let is_value = self.called(node).is_some_and(|(_, name)| VALUE_MACROS.contains(&name));
                let words = words(self.text(node));
                if is_value { names.given.extend(words) } else { names.names.extend(words) }
                return true;
            }
            _ => {}
        }
        let pattern = node.child_by_field_name("pattern");
        node.children(&mut node.walk()).filter(Node::is_named).all(|child| {
            let takes = is_pattern || Some(child) == pattern || child.kind() == "closure_parameters";
            self.taken(child, takes, depth + 1, names)
        })
    }

    fn coverage(&mut self, node: Node<'_>) {
        let Some(body) = node.child_by_field_name("body").filter(|_| self.is_certain && !node.has_error()) else {
            return;
        };
        let mut arms = Vec::new();
        for arm in body.children(&mut body.walk()).filter(|child| child.kind() == "match_arm") {
            let is_conditional = arm.children(&mut arm.walk()).any(|child| child.kind() == "attribute_item");
            let pattern = arm.child_by_field_name("pattern").and_then(|pattern| pattern.named_child(0));
            let Some(pattern) = pattern.filter(|_| !is_conditional) else {
                return;
            };
            if !self.named_variants(pattern, &mut arms) {
                return;
            }
        }
        if !arms.is_empty() {
            let (scope, line, is_test) = (self.scope, Self::line(node), self.is_test);
            self.facts.matches.push(Match { scope, line, arms, is_test });
        }
    }

    /// Whether the pattern only takes values of the variants that it names.
    fn named_variants(&self, pattern: Node<'_>, arms: &mut Vec<Path>) -> bool {
        let mut open = vec![pattern];
        while let Some(pattern) = open.pop() {
            let name = match pattern.kind() {
                "or_pattern" | "reference_pattern" => {
                    for child in pattern.children(&mut pattern.walk()) {
                        match child.kind() {
                            // It takes every value, and has no name in the tree.
                            "_" => return false,
                            "mutable_specifier" => {}
                            _ if child.is_named() => open.push(child),
                            _ => {}
                        }
                    }
                    continue;
                }
                "captured_pattern" => match pattern.named_child(1) {
                    Some(inner) => {
                        open.push(inner);
                        continue;
                    }
                    None => return false,
                },
                "scoped_identifier" => Some(pattern),
                "tuple_struct_pattern" | "struct_pattern" => pattern.child_by_field_name("type"),
                _ => None,
            };
            let Some(path) = name.and_then(|name| self.names(name)) else {
                return false;
            };
            arms.push(path.into());
        }
        true
    }

    /// Whether the block declares names that only the code inside sees.
    fn has_items(&self, block: Node<'_>) -> bool {
        block.children(&mut block.walk()).any(|child| {
            let kind = child.kind();
            kind.ends_with("_item") && !matches!(kind, "attribute_item" | "inner_attribute_item" | "impl_item")
                || matches!(kind, "use_declaration" | "macro_definition" | "extern_crate_declaration")
                || self.called(child).is_some()
        })
    }
}

fn has_child(node: Node<'_>, kind: &str) -> bool {
    node.children(&mut node.walk()).any(|child| child.kind() == kind)
}

#[derive(Default)]
struct Taken<'a> {
    /// Names that are or can be bound again.
    names: HashSet<&'a str>,
    /// Names that only macros which stand for values were given.
    given: HashSet<&'a str>,
}
