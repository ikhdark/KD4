//! Collects the items of a Rust file and hands their bodies to the expression walk.

use tree_sitter::Node;

use super::tree::column;
use super::tree::end_line;
use super::tree::field;
use super::tree::header;
use super::tree::line;
use super::tree::named_children;
use super::tree::text;
use crate::facts::Arity;
use crate::facts::DOC_BYTES;
use crate::facts::ExprId;
use crate::facts::FactsBuilder;
use crate::facts::ModuleDeclaration;
use crate::facts::NameId;
use crate::facts::Reference;
use crate::facts::ReferenceKind;
use crate::facts::SIGNATURE_BYTES;
use crate::facts::Symbol;
use crate::facts::SymbolId;
use crate::facts::SymbolKind;
use crate::facts::TypeExpr;
use crate::facts::Visibility;
use crate::facts::one_line;

mod attributes;
mod expressions;
mod imports;
mod macro_items;
mod patterns;
mod tokens;
mod types;

use attributes::ItemPrefix;

/// Generated code can nest without bound; real code stays far below this.
const MAX_DEPTH: usize = 400;

pub(super) fn extract(root: Node<'_>, source: &str, builder: &mut FactsBuilder) {
    let module = builder.intern("");
    let mut walk = Walk { source, builder, locals: Vec::new(), generics: Vec::new(), in_pattern: false, depth: 0 };
    walk.items(root, &Context { module, scope: None, owner: None, implements: None, test: false });
}

/// What surrounds the node being visited.
#[derive(Clone, Copy)]
struct Context {
    /// Inline module path inside the file.
    module: NameId,
    /// The innermost symbol around the node.
    scope: Option<SymbolId>,
    owner: Option<NameId>,
    implements: Option<NameId>,
    test: bool,
}

struct Walk<'s, 'b> {
    source: &'s str,
    builder: &'b mut FactsBuilder,
    /// Local variables in scope, innermost last.
    locals: Vec<(&'s str, ExprId)>,
    /// Type parameters in scope with the traits that bound them.
    generics: Vec<(&'s str, String)>,
    /// The tokens being read are a pattern, as in `matches!`.
    in_pattern: bool,
    depth: usize,
}

/// The name of a symbol and the node that spells it.
#[derive(Clone, Copy)]
struct Named<'tree, 's> {
    node: Node<'tree>,
    name: &'s str,
    name_line: u32,
}

impl<'s> Walk<'s, '_> {
    fn text(&self, node: Node<'_>) -> &'s str {
        text(node, self.source)
    }

    /// Visit every item or statement below `parent`, pairing items with the
    /// attributes and documentation in front of them.
    fn items(&mut self, parent: Node<'_>, context: &Context) {
        let mut prefix = ItemPrefix::default();
        let mut cursor = parent.walk();
        for node in parent.named_children(&mut cursor) {
            if prefix.observe(node, self.source) {
                continue;
            }
            let prefix = std::mem::take(&mut prefix);
            if !self.item(node, &prefix, context) {
                if matches!(parent.kind(), "source_file" | "declaration_list") {
                    let call = if node.kind() == "expression_statement" { node.named_child(0) } else { Some(node) };
                    let arguments = call
                        .filter(|call| call.kind() == "macro_invocation")
                        .and_then(|call| named_children(call).into_iter().find(|child| child.kind() == "token_tree"));
                    if let Some(arguments) = arguments {
                        self.macro_items(arguments, context);
                    }
                }
                self.expression(node, context);
            }
        }
    }

    /// Returns false when the node is not an item.
    fn item(&mut self, node: Node<'_>, prefix: &ItemPrefix<'_, 's>, context: &Context) -> bool {
        let context = &Context { test: context.test || prefix.test, ..*context };
        match node.kind() {
            "function_item" | "function_signature_item" => self.function(node, prefix, context),
            "struct_item" => self.data_type(node, prefix, context, SymbolKind::Struct),
            "union_item" => self.data_type(node, prefix, context, SymbolKind::Union),
            "enum_item" => self.data_type(node, prefix, context, SymbolKind::Enum),
            "trait_item" => self.trait_item(node, prefix, context),
            "impl_item" => self.impl_item(node, context),
            "mod_item" => self.module(node, prefix, context),
            "const_item" => self.value_item(node, prefix, context, SymbolKind::Constant),
            "static_item" => self.value_item(node, prefix, context, SymbolKind::Variable),
            "type_item" | "associated_type" => self.type_alias(node, prefix, context),
            "macro_definition" => self.macro_definition(node, prefix, context),
            "use_declaration" => self.use_declaration(node, context),
            "foreign_mod_item" => {
                if let Some(body) = field(node, "body") {
                    self.items(body, context);
                }
            }
            "extern_crate_declaration" => {}
            _ => return false,
        }
        self.attribute_references(prefix, context);
        true
    }

    fn named<'tree>(&self, node: Node<'tree>) -> Option<Named<'tree, 's>> {
        let name = field(node, "name")?;
        let written = self.text(name);
        Some(Named { node, name: written.strip_prefix("r#").unwrap_or(written), name_line: line(name) })
    }

    fn declare(
        &mut self,
        named: Named<'_, 's>,
        kind: SymbolKind,
        prefix: &ItemPrefix<'_, 's>,
        context: &Context,
    ) -> Symbol {
        let Named { node, name, name_line } = named;
        let start = prefix.start.unwrap_or(node);
        let signature = one_line(header(node.start_byte(), node, self.source), SIGNATURE_BYTES);
        Symbol {
            name: self.builder.intern(name),
            kind,
            owner: context.owner,
            implements: context.implements,
            parent: context.scope,
            module: context.module,
            start_line: line(start),
            end_line: end_line(node),
            name_line,
            start_byte: start.start_byte() as u32,
            end_byte: node.end_byte() as u32,
            signature,
            doc: one_line(&prefix.doc, DOC_BYTES),
            arity: None,
            takes_receiver: false,
            value_type: None,
            visibility: self.visibility(node, context),
            test: context.test,
            entry: prefix.entry,
        }
    }

    fn visibility(&self, node: Node<'_>, context: &Context) -> Visibility {
        // A trait's members are as visible as the trait, for every implementor too.
        if context.implements.is_some() {
            return Visibility::Public;
        }
        let mut cursor = node.walk();
        let modifier = node
            .named_children(&mut cursor)
            .take(3)
            .find(|child| child.kind() == "visibility_modifier");
        match modifier.map(|modifier| self.text(modifier)) {
            None => Visibility::Private,
            Some("pub") => Visibility::Public,
            Some(_) => Visibility::Package,
        }
    }

    fn function(&mut self, node: Node<'_>, prefix: &ItemPrefix<'_, 's>, context: &Context) {
        let Some(named) = self.named(node) else { return };
        let kind = if context.owner.is_some() { SymbolKind::Method } else { SymbolKind::Function };
        let mut symbol = self.declare(named, kind, prefix, context);
        symbol.entry |= named.name == "main" && context.owner.is_none() && context.scope.is_none();
        // A nested function sees no local of the function around it.
        let outer = std::mem::take(&mut self.locals);
        let generics = self.generics.len();
        self.bind_generics(node);
        symbol.value_type = field(node, "return_type").map(|written| self.type_name(written));
        let parameters = field(node, "parameters").map(named_children).unwrap_or_default();
        let mut count = 0;
        let mut variadic = false;
        for parameter in &parameters {
            match parameter.kind() {
                "self_parameter" => symbol.takes_receiver = true,
                // `self: Arc<Self>` is written like any other parameter.
                "parameter" if self.is_typed_self(*parameter) => symbol.takes_receiver = true,
                "parameter" => count += 1,
                "variadic_parameter" => variadic = true,
                _ => {}
            }
        }
        let arity = Arity::exactly(count);
        symbol.arity = Some(if variadic { Arity { max: u16::MAX, ..arity } } else { arity });
        let id = self.builder.symbol(symbol);
        // Items inside a body belong to the function, not to the type around it.
        let inner = Context { scope: Some(id), owner: None, implements: None, ..*context };
        self.generic_references(node, &inner);
        for parameter in parameters {
            if parameter.kind() != "parameter" {
                continue;
            }
            let written = field(parameter, "type");
            if let Some(written) = written {
                self.type_references(written, &inner);
            }
            if let Some(pattern) = field(parameter, "pattern") {
                let value = written.map(|written| {
                    let name = self.type_name(written);
                    self.builder.expression(TypeExpr::Written(name))
                });
                self.bind_pattern(pattern, value, &inner);
            }
        }
        if let Some(written) = field(node, "return_type") {
            self.type_references(written, &inner);
        }
        if let Some(body) = field(node, "body") {
            self.block(body, &inner);
        }
        self.generics.truncate(generics);
        self.locals = outer;
    }

    fn is_typed_self(&self, parameter: Node<'_>) -> bool {
        field(parameter, "pattern").is_some_and(|name| self.text(name).trim_start_matches("mut ").trim() == "self")
    }

    fn data_type(
        &mut self,
        node: Node<'_>,
        prefix: &ItemPrefix<'_, 's>,
        context: &Context,
        kind: SymbolKind,
    ) {
        let Some(named) = self.named(node) else { return };
        let symbol = self.declare(named, kind, prefix, context);
        let owner = symbol.name;
        let id = self.builder.symbol(symbol);
        let generics = self.generics.len();
        self.bind_generics(node);
        let inner = Context { scope: Some(id), ..*context };
        self.generic_references(node, &inner);
        let members = Context { owner: Some(owner), implements: None, ..inner };
        if let Some(body) = field(node, "body") {
            self.members(body, &members);
        }
        self.generics.truncate(generics);
    }

    /// Fields and variants of a struct, union, enum or variant body.
    fn members(&mut self, body: Node<'_>, context: &Context) {
        let mut prefix = ItemPrefix::default();
        let mut position = 0;
        for member in named_children(body) {
            if prefix.observe(member, self.source) {
                continue;
            }
            let prefix = std::mem::take(&mut prefix);
            self.attribute_references(&prefix, context);
            match member.kind() {
                "field_declaration" => {
                    let Some(named) = self.named(member) else { continue };
                    let mut symbol = self.declare(named, SymbolKind::Field, &prefix, context);
                    if let Some(written) = field(member, "type") {
                        symbol.value_type = Some(self.type_name(written));
                        self.type_references(written, context);
                    }
                    self.builder.symbol(symbol);
                }
                "enum_variant" => {
                    let Some(named) = self.named(member) else { continue };
                    let mut symbol = self.declare(named, SymbolKind::Variant, &prefix, context);
                    symbol.visibility = Visibility::Public;
                    let body = field(member, "body");
                    if let Some(body) = body.filter(|body| body.kind() == "ordered_field_declaration_list") {
                        let mut cursor = body.walk();
                        let count = body.children_by_field_name("type", &mut cursor).count();
                        symbol.arity = Some(Arity::exactly(count));
                    }
                    let variant = self.builder.symbol(symbol);
                    if let Some(body) = body {
                        let name = self.builder.intern(named.name);
                        self.members(body, &Context { owner: Some(name), scope: Some(variant), ..*context });
                    }
                }
                "visibility_modifier" => {}
                // The bare types of a tuple struct are its fields `0`, `1`, ...
                _ if body.kind() == "ordered_field_declaration_list" => {
                    let name = self.builder.intern(&position.to_string());
                    position += 1;
                    let value_type = Some(self.type_name(member));
                    self.type_references(member, context);
                    let named = Named { node: member, name: "", name_line: line(member) };
                    let symbol = self.declare(named, SymbolKind::Field, &prefix, context);
                    self.builder.symbol(Symbol { name, value_type, ..symbol });
                }
                _ => {}
            }
        }
    }

    fn trait_item(&mut self, node: Node<'_>, prefix: &ItemPrefix<'_, 's>, context: &Context) {
        let Some(named) = self.named(node) else { return };
        let symbol = self.declare(named, SymbolKind::Trait, prefix, context);
        let owner = symbol.name;
        let visibility = symbol.visibility;
        let id = self.builder.symbol(symbol);
        let generics = self.generics.len();
        self.bind_generics(node);
        let inner = Context { scope: Some(id), ..*context };
        self.generic_references(node, &inner);
        // Members of a supertrait can be called on the trait as well.
        for bound in field(node, "bounds").map(named_children).unwrap_or_default() {
            if matches!(bound.kind(), "type_identifier" | "scoped_type_identifier" | "generic_type") {
                self.implement_reference(bound, None, &inner);
            }
        }
        if let Some(body) = field(node, "body") {
            let first = self.builder.facts.symbols.len();
            self.items(body, &Context { owner: Some(owner), implements: None, ..inner });
            // Trait members take the visibility of the trait, not their own (absent) modifier.
            for member in &mut self.builder.facts.symbols[first..] {
                if member.owner == Some(owner) {
                    member.visibility = visibility;
                }
            }
        }
        self.generics.truncate(generics);
    }

    fn impl_item(&mut self, node: Node<'_>, context: &Context) {
        let Some(target) = field(node, "type") else { return };
        let generics = self.generics.len();
        self.bind_generics(node);
        let owner = self.type_path(target);
        let implements = field(node, "trait").map(|written| self.type_path(written));
        if let Some(written) = field(node, "trait") {
            let receiver = self.builder.expression(TypeExpr::Written(owner));
            self.implement_reference(written, Some(receiver), context);
        }
        self.generic_references(node, context);
        for argument in field(target, "type_arguments").map(named_children).unwrap_or_default() {
            self.type_references(argument, context);
        }
        if let Some(body) = field(node, "body") {
            self.items(body, &Context { owner: Some(owner), implements, ..*context });
        }
        self.generics.truncate(generics);
    }

    fn module(&mut self, node: Node<'_>, prefix: &ItemPrefix<'_, 's>, context: &Context) {
        let Some(named) = self.named(node) else { return };
        let symbol = self.declare(named, SymbolKind::Module, prefix, context);
        let name = symbol.name;
        let id = self.builder.symbol(symbol);
        let Some(body) = field(node, "body") else {
            let path = prefix.path.map(|path| self.builder.intern(path));
            self.builder.facts.modules.push(ModuleDeclaration {
                parent: context.module,
                name,
                path,
                test: context.test,
            });
            return;
        };
        let outer = self.builder.facts.name(context.module);
        let path = if outer.is_empty() { named.name.to_owned() } else { format!("{outer}::{}", named.name) };
        let module = self.builder.intern(&path);
        self.items(body, &Context { module, scope: Some(id), ..*context });
    }

    fn value_item(
        &mut self,
        node: Node<'_>,
        prefix: &ItemPrefix<'_, 's>,
        context: &Context,
        kind: SymbolKind,
    ) {
        let Some(named) = self.named(node) else { return };
        let mut symbol = self.declare(named, kind, prefix, context);
        let written = field(node, "type");
        symbol.value_type = written.map(|written| self.type_name(written));
        // `const _: () = assert!(..)` is checked by the compiler, never named.
        symbol.entry |= named.name == "_";
        let id = self.builder.symbol(symbol);
        let inner = Context { scope: Some(id), ..*context };
        if let Some(written) = written {
            self.type_references(written, &inner);
        }
        if let Some(value) = field(node, "value") {
            self.expression(value, &inner);
        }
    }

    fn type_alias(&mut self, node: Node<'_>, prefix: &ItemPrefix<'_, 's>, context: &Context) {
        let Some(named) = self.named(node) else { return };
        let mut symbol = self.declare(named, SymbolKind::TypeAlias, prefix, context);
        let target = field(node, "type");
        symbol.value_type = target.map(|target| self.type_name(target));
        let id = self.builder.symbol(symbol);
        let inner = Context { scope: Some(id), ..*context };
        for part in [target, field(node, "bounds")].into_iter().flatten() {
            self.type_references(part, &inner);
        }
    }

    fn macro_definition(&mut self, node: Node<'_>, prefix: &ItemPrefix<'_, 's>, context: &Context) {
        let Some(named) = self.named(node) else { return };
        let mut symbol = self.declare(named, SymbolKind::Macro, prefix, context);
        symbol.signature = one_line(&format!("macro_rules! {}", named.name), SIGNATURE_BYTES);
        if prefix.exported_macro {
            symbol.visibility = Visibility::Public;
        }
        let id = self.builder.symbol(symbol);
        let inner = Context { scope: Some(id), ..*context };
        for rule in named_children(node) {
            if let Some(body) = field(rule, "right") {
                self.tokens(body, &inner);
            }
        }
    }

    fn reference(
        &mut self,
        kind: ReferenceKind,
        name: Node<'_>,
        qualifier: Option<NameId>,
        receiver: Option<ExprId>,
        arguments: Option<usize>,
        context: &Context,
    ) {
        let written = self.text(name);
        let name_id = self.builder.intern(written.strip_prefix("r#").unwrap_or(written));
        self.builder.facts.references.push(Reference {
            name: name_id,
            qualifier,
            receiver,
            kind,
            arguments: arguments.map(|count| u16::try_from(count).unwrap_or(u16::MAX)),
            scope: context.scope,
            line: line(name),
            column: column(name),
        });
    }
}
