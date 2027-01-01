//! Turns JavaScript functions, types, namespaces and variables into symbols.

use tree_sitter::Node;

use super::Step;
use super::Variable;
use super::Walker;
use super::bindings::is_function;
use super::modules::unquoted;
use crate::extract::tree::field;
use crate::extract::tree::lexical::Binding;
use crate::extract::tree::lexical::Context;
use crate::extract::tree::lexical::Definition;
use crate::extract::tree::named_children;
use crate::facts::NameId;
use crate::facts::ReferenceKind;
use crate::facts::SymbolKind;
use crate::facts::Visibility;

impl<'t> Walker<'t, '_, '_> {
    /// Reads a declaration whose symbol covers `whole`, such as the `export` around it.
    pub(super) fn declaration(&mut self, node: Node<'t>, whole: Node<'t>, exported: bool) {
        let name = field(node, "name");
        let visibility = if exported {
            Visibility::Public
        } else {
            Visibility::Private
        };
        let definition = |kind| {
            let name = name?;
            let text = self.text(name);
            Some(Definition {
                visibility,
                // An expression goes to the code around it, which no name shows.
                entry: matches!(node.kind(), "function_expression" | "generator_function" | "class"),
                ..Definition::new(text, name, kind, whole)
            })
        };
        match node.kind() {
            "lexical_declaration" | "variable_declaration" => self.variables(node, whole, exported),
            "function_declaration"
            | "generator_function_declaration"
            | "function_signature"
            | "function_expression"
            | "generator_function" => match definition(SymbolKind::Function) {
                Some(definition) => self.define_function(node, definition),
                None => self.queue_children(node),
            },
            "class_declaration" | "abstract_class_declaration" | "class" => {
                match definition(SymbolKind::Class) {
                    Some(definition) => self.define_class(node, definition),
                    None => self.queue_children(node),
                }
            }
            "interface_declaration" => {
                if let Some(definition) = definition(SymbolKind::Interface) {
                    self.define_interface(node, definition);
                }
            }
            "type_alias_declaration" => {
                if let Some(definition) = definition(SymbolKind::TypeAlias) {
                    self.define_type_alias(node, definition);
                }
            }
            "enum_declaration" => {
                if let Some(definition) = definition(SymbolKind::Enum) {
                    self.define_enum(node, definition);
                }
            }
            "internal_module" | "module" => {
                if let Some(definition) = definition(SymbolKind::Module) {
                    self.define_namespace(node, definition);
                }
            }
            "ambient_declaration" => match node.named_child(0) {
                // `declare global { .. }` adds to the file's own level.
                Some(block) if block.kind() == "statement_block" => self.queue_children(block),
                Some(inner) => self.declaration(inner, whole, exported),
                None => {}
            },
            _ => self.queue(Some(node)),
        }
    }

    /// Defines a function or method and enters it.
    pub(super) fn define_function(
        &mut self,
        function: Node<'t>,
        mut definition: Definition<'t, '_>,
    ) {
        let context = self.scopes.context();
        definition.arity = Some(self.arity(function));
        definition.value_type = field(function, "return_type")
            .and_then(|annotation| annotation.named_child(0))
            .map(|written| self.scopes.intern_line(self.text(written)));
        let end = field(function, "body").unwrap_or(function);
        definition.signature.end = if end == function {
            function.end_byte()
        } else {
            end.start_byte()
        };
        // An arrow function keeps the `this` around it.
        let owner = if function.kind() == "arrow_function" {
            context.owner
        } else {
            definition.owner
        };
        let constructor = definition.owner.is_some() && definition.name == "constructor";
        let symbol = Some(self.scopes.define(definition));
        self.enter_function(
            function,
            Context {
                symbol,
                owner,
                constructor,
                local: true,
                ..context
            },
        );
    }

    pub(super) fn enter_function(&mut self, function: Node<'t>, context: Context) {
        self.enter(context);
        if is_function(function)
            && let Some(name) = field(function, "name")
        {
            // Its own name can differ from the one it is defined under.
            let name = self.text(name);
            let facts = &self.scopes.builder.facts;
            let symbol = context
                .symbol
                .and_then(|symbol| facts.symbols.get(symbol as usize));
            let is_symbol = symbol.is_some_and(|symbol| facts.name(symbol.name) == name);
            let binding = if is_symbol {
                Binding::Symbol
            } else {
                Binding::Local(self.scopes.unknown)
            };
            self.scopes.declare(name, binding);
        }
        self.declare_type_parameters(function);
        self.declare_parameters(function);
        let body = field(function, "body");
        if let Some(body) = body {
            self.hoist(body);
        }
        let result = field(function, "return_type").or_else(|| field(function, "type"));
        let computed =
            field(function, "name").filter(|name| name.kind() == "computed_property_name");
        for part in [
            body,
            result,
            field(function, "parameters"),
            field(function, "type_parameters"),
            computed,
        ] {
            self.queue(part);
        }
    }

    /// A class in the middle of an expression.
    pub(super) fn class_expression(&mut self, node: Node<'t>) {
        if field(node, "name").is_some() {
            return self.declaration(node, node, false);
        }
        self.enter(Context {
            owner: None,
            base: None,
            local: true,
            ..self.scopes.context()
        });
        self.declare_type_parameters(node);
        self.queue_children(node);
    }

    fn define_class(&mut self, node: Node<'t>, mut definition: Definition<'t, '_>) {
        let body = field(node, "body");
        definition.kind = SymbolKind::Class;
        definition.signature.end = body.map_or(node.end_byte(), |body| body.start_byte());
        // Decorators in front of the class say less than the class itself.
        let mut cursor = node.walk();
        if definition.first == node
            && let Some(keyword) = node
                .children(&mut cursor)
                .find(|part| part.kind() != "decorator")
        {
            definition.signature.start = keyword.start_byte();
        }
        let owner = self.scopes.builder.intern(definition.name);
        let symbol = Some(self.scopes.define(definition));
        let parts = named_children(node);
        let heritage = parts.iter().find(|part| part.kind() == "class_heritage");
        let clauses = heritage
            .map(|heritage| named_children(*heritage))
            .unwrap_or_default();
        let extended = clauses.iter().find_map(|clause| match clause.kind() {
            "extends_clause" => field(*clause, "value"),
            "implements_clause" => None,
            _ => Some(*clause),
        });
        let base = extended.and_then(|extended| self.path(extended));
        let base_name = base.as_ref().map(|base| self.scopes.builder.intern(base));
        self.enter(Context {
            symbol,
            owner: Some(owner),
            owner_symbol: symbol,
            base: base_name,
            local: true,
            constructor: false,
            ..self.scopes.context()
        });
        self.declare_type_parameters(node);
        if let Some(body) = body {
            self.class_members(body, owner);
        }
        for clause in clauses {
            match clause.kind() {
                "extends_clause" => self.queue(field(clause, "type_arguments")),
                "implements_clause" => {
                    for implemented in named_children(clause) {
                        self.type_name(implemented, ReferenceKind::Implement);
                    }
                }
                _ => {}
            }
        }
        match (extended, base) {
            (Some(extended), Some(path)) => {
                self.refer_path(extended, &path, ReferenceKind::Implement, None)
            }
            // A call such as `mixin(Base)`.
            (Some(extended), None) => self.queue(Some(extended)),
            (None, _) => {}
        }
        self.queue_all(
            parts
                .into_iter()
                .filter(|part| matches!(part.kind(), "decorator" | "type_parameters"))
                .collect(),
        );
    }

    fn define_interface(&mut self, node: Node<'t>, mut definition: Definition<'t, '_>) {
        let body = field(node, "body");
        definition.signature.end = body.map_or(node.end_byte(), |body| body.start_byte());
        let owner = self.enter_type(definition);
        self.declare_type_parameters(node);
        if let Some(body) = body {
            self.class_members(body, owner);
        }
        for part in named_children(node) {
            match part.kind() {
                "extends_type_clause" => {
                    for extended in named_children(part) {
                        self.type_name(extended, ReferenceKind::Implement);
                    }
                }
                "type_parameters" => self.queue(Some(part)),
                _ => {}
            }
        }
    }

    /// Defines a type that is not a class and enters it.
    fn enter_type(&mut self, definition: Definition<'t, '_>) -> NameId {
        let owner = self.scopes.builder.intern(definition.name);
        let symbol = Some(self.scopes.define(definition));
        self.enter(Context {
            symbol,
            owner: Some(owner),
            owner_symbol: symbol,
            base: None,
            local: true,
            constructor: false,
            ..self.scopes.context()
        });
        owner
    }

    fn define_type_alias(&mut self, node: Node<'t>, mut definition: Definition<'t, '_>) {
        let value = field(node, "value");
        let mut objects = Vec::new();
        let mut others = Vec::new();
        let mut pending: Vec<Node<'t>> = value.into_iter().collect();
        while let Some(part) = pending.pop() {
            match part.kind() {
                "object_type" => objects.push(part),
                "union_type" | "intersection_type" | "parenthesized_type" => {
                    pending.extend(named_children(part))
                }
                _ => others.push(part),
            }
        }
        // An alias with members of its own is a type of its own.
        if objects.is_empty() {
            definition.value_type = value.map(|value| self.scopes.intern_line(self.text(value)));
        }
        let owner = self.enter_type(definition);
        self.declare_type_parameters(node);
        self.queue_all(others);
        for object in objects {
            self.class_members(object, owner);
        }
        self.queue(field(node, "type_parameters"));
    }

    fn define_enum(&mut self, node: Node<'t>, mut definition: Definition<'t, '_>) {
        let body = field(node, "body");
        definition.signature.end = body.map_or(node.end_byte(), |body| body.start_byte());
        let owner = self.enter_type(definition);
        for member in body.map(named_children).unwrap_or_default() {
            let name = field(member, "name").unwrap_or(member);
            if member.kind() == "comment" {
                self.scopes.comment(member);
                continue;
            }
            self.queue(field(member, "value"));
            let text = unquoted(self.text(name));
            self.scopes.define(Definition {
                owner: Some(owner),
                ..Definition::new(text, name, SymbolKind::Variant, member)
            });
        }
    }

    fn define_namespace(&mut self, node: Node<'t>, mut definition: Definition<'t, '_>) {
        let Some(body) = field(node, "body") else {
            return;
        };
        let context = self.scopes.context();
        // `declare module "pkg"` describes another file.
        if definition.name_node.kind() == "string" {
            return self.queue_children(body);
        }
        definition.signature.end = body.start_byte();
        let outer = self.scopes.builder.facts.name(context.module);
        let separator = if outer.is_empty() { "" } else { "::" };
        let module = format!("{outer}{separator}{}", definition.name.replace('.', "::"));
        let module = self.scopes.builder.intern(&module);
        let symbol = Some(self.scopes.define(definition));
        self.enter(Context {
            symbol,
            module,
            ..context
        });
        self.queue_children(body);
    }

    fn variables(&mut self, node: Node<'t>, whole: Node<'t>, exported: bool) {
        let constant = field(node, "kind").is_some_and(|kind| kind.kind() == "const");
        let mut declarators = named_children(node);
        declarators.retain(|declarator| declarator.kind() == "variable_declarator");
        let alone = declarators.len() == 1;
        for declarator in declarators.into_iter().rev() {
            let whole = if alone { whole } else { declarator };
            self.steps.push(Step::Variable(Variable {
                declarator,
                whole,
                constant,
                exported,
            }));
        }
    }

    pub(super) fn variable(&mut self, variable: &Variable<'t>) {
        let Variable {
            declarator,
            whole,
            constant,
            exported,
        } = *variable;
        let Some(name) = field(declarator, "name") else {
            return;
        };
        let value = field(declarator, "value");
        let annotation = field(declarator, "type");
        if let Some(module) = value.and_then(|value| self.module_source(value)) {
            return self.bind_module(variable, name, &module);
        }
        let inner = value.map(|value| self.unwrapped(value, &mut Vec::new()));
        if let Some(object) =
            inner.filter(|inner| inner.kind() == "object" && name.kind() == "identifier")
        {
            self.objects.insert(self.text(name), object);
        }
        let defines = inner.is_some_and(|inner| self.defines_symbol(inner));
        if self.scopes.context().local && !defines {
            return self.local_variable(name, annotation, value);
        }
        let kind = if constant {
            SymbolKind::Constant
        } else {
            SymbolKind::Variable
        };
        let visibility = if exported {
            Visibility::Public
        } else {
            Visibility::Private
        };
        if name.kind() == "identifier" {
            let definition = Definition {
                visibility,
                ..Definition::new(self.text(name), name, kind, whole)
            };
            return match value {
                Some(value) => self.define_value(definition, value, annotation),
                None => {
                    self.define_constant(definition, annotation);
                    self.queue(annotation);
                }
            };
        }
        let pattern = self.pattern(name, self.scopes.unknown);
        let mut first = None;
        for leaf in &pattern.leaves {
            let definition = Definition {
                visibility,
                ..Definition::new(self.text(leaf.node), leaf.node, kind, whole)
            };
            let symbol = self.scopes.define(definition);
            first = first.or(Some(symbol));
        }
        self.enter(Context {
            symbol: first,
            local: true,
            ..self.scopes.context()
        });
        self.queue(value);
        self.queue_all(pattern.expressions);
        self.queue(annotation);
    }

    fn local_variable(
        &mut self,
        name: Node<'t>,
        annotation: Option<Node<'t>>,
        value: Option<Node<'t>>,
    ) {
        let known = match (annotation, value) {
            (Some(annotation), _) => self.written_type(annotation),
            (None, Some(value)) => self.type_of(value),
            (None, None) => self.scopes.unknown,
        };
        let pattern = self.pattern(name, known);
        self.queue(value);
        self.queue_all(pattern.expressions);
        self.queue(annotation);
        for leaf in pattern.leaves {
            let name = self.text(leaf.node);
            // Blocks and functions declare their names first. Only a stray `var` is new here.
            if self.scopes.is_local(name) {
                self.scopes.refine(name, leaf.value);
            } else {
                self.scopes.declare(name, Binding::Local(leaf.value));
            }
        }
    }

    /// Defines a name as the function, class or plain value it is given.
    pub(super) fn define_value(
        &mut self,
        mut definition: Definition<'t, '_>,
        value: Node<'t>,
        annotation: Option<Node<'t>>,
    ) {
        let mut types: Vec<Node<'t>> = annotation.into_iter().collect();
        let inner = self.unwrapped(value, &mut types);
        if is_function(inner) || inner.kind() == "method_definition" {
            definition.kind = if definition.owner.is_some() {
                SymbolKind::Method
            } else {
                SymbolKind::Function
            };
            self.define_function(inner, definition);
        } else if inner.kind() == "class" {
            self.define_class(inner, definition);
        } else {
            let owner = self.scopes.builder.intern(definition.name);
            if annotation.is_none() {
                let known = self.type_of(value);
                definition.value_type = self.scopes.written_name(known);
            }
            self.define_constant(definition, annotation);
            if inner.kind() == "object" {
                self.object_members(inner, owner);
            } else {
                self.queue(Some(inner));
            }
        }
        self.queue_all(types);
    }

    fn define_constant(
        &mut self,
        mut definition: Definition<'t, '_>,
        annotation: Option<Node<'t>>,
    ) {
        if let Some(annotation) = annotation {
            let written = self.written_type(annotation);
            definition.value_type = self.scopes.written_name(written);
        }
        let symbol = Some(self.scopes.define(definition));
        self.enter(Context {
            symbol,
            owner: None,
            local: true,
            ..self.scopes.context()
        });
    }
}
