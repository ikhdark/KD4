//! Turns Python functions, classes, type aliases and assignments into symbols.

use tree_sitter::Node;

use super::Level;
use super::Step;
use super::Walker;
use crate::extract::tree::field;
use crate::extract::tree::lexical::Binding;
use crate::extract::tree::lexical::Context;
use crate::extract::tree::lexical::Definition;
use crate::extract::tree::named_children;
use crate::facts::ExprId;
use crate::facts::ReferenceKind;
use crate::facts::SymbolKind;
use crate::facts::TypeExpr;
use crate::facts::Visibility;

/// Decorators that change a definition without handing it to anyone else.
const PLAIN_DECORATORS: [&str; 17] = [
    "abstractmethod",
    "cache",
    "cached_property",
    "classmethod",
    "contextmanager",
    "asynccontextmanager",
    "dataclass",
    "deleter",
    "final",
    "getter",
    "lru_cache",
    "overload",
    "override",
    "property",
    "setter",
    "staticmethod",
    "wraps",
];

/// Bases that add no members of their own.
const MARKER_BASES: [&str; 4] = ["Generic", "Protocol", "ABC", "object"];

/// Methods whose assignments to `self` declare the fields.
const INITIALIZERS: [&str; 2] = ["__init__", "__post_init__"];

pub(super) fn visibility(name: &str) -> Visibility {
    if is_dunder(name) || !name.starts_with('_') {
        Visibility::Public
    } else if name.starts_with("__") {
        Visibility::Private
    } else {
        Visibility::Package
    }
}

fn is_dunder(name: &str) -> bool {
    name.len() > 4 && name.starts_with("__") && name.ends_with("__")
}

/// The last segment of a path.
fn last_segment(path: &str) -> &str {
    path.rsplit_once('.').map_or(path, |(_, name)| name)
}

impl<'t, 's> Walker<'t, 's, '_> {
    /// `whole` includes the decorators.
    pub(super) fn define_function(&mut self, node: Node<'t>, whole: Node<'t>) {
        let Some(name_node) = field(node, "name") else {
            return self.queue_children(node);
        };
        let name = self.text(name_node);
        let context = self.scopes.context();
        let is_method = self.level() == Level::Class;
        let decorators = decorators(whole);
        let decorator_names = self.decorator_names(&decorators);
        let is_static = decorator_names.contains(&"staticmethod");
        let has_receiver = is_method && !is_static;
        let body = field(node, "body");
        let mut definition = Definition::new(name, name_node, SymbolKind::Function, whole);
        if is_method {
            definition.kind = SymbolKind::Method;
            definition.owner = context.owner;
        }
        definition.takes_receiver = has_receiver && !decorator_names.contains(&"classmethod");
        definition.signature = self.header(node, body);
        definition.doc = body.and_then(|body| self.docstring(body));
        definition.arity = Some(self.arity(node, has_receiver));
        definition.value_type =
            field(node, "return_type").map(|written| self.scopes.intern_line(self.text(written)));
        definition.visibility = visibility(name);
        definition.test = name.starts_with("test_") || name == "test";
        definition.entry = is_dunder(name) || self.is_registered(&decorator_names);
        let symbol = Some(self.scopes.define(definition));
        let constructor = is_method && INITIALIZERS.contains(&name);
        self.enter(Context {
            symbol,
            constructor,
            local: true,
            ..context
        });
        self.declare_type_parameters(field(node, "type_parameters"));
        self.steps.push(Step::Body {
            function: node,
            has_receiver,
        });
        self.queue(field(node, "return_type"));
        self.queue(field(node, "parameters"));
        self.queue(field(node, "type_parameters"));
        self.queue_all(decorators);
    }

    pub(super) fn function_body(&mut self, function: Node<'t>, has_receiver: bool) {
        let Some(body) = field(function, "body") else {
            return;
        };
        let receiver = has_receiver.then(|| self.scopes.builder.expression(TypeExpr::Owner));
        self.enter(self.scopes.context());
        self.declare_parameters(function, receiver);
        self.hoist(body);
        self.queue(Some(body));
    }

    pub(super) fn define_class(&mut self, node: Node<'t>, whole: Node<'t>) {
        let Some(name_node) = field(node, "name") else {
            return self.queue_children(node);
        };
        let name = self.text(name_node);
        let decorators = decorators(whole);
        let body = field(node, "body");
        let mut definition = Definition::new(name, name_node, SymbolKind::Class, whole);
        definition.signature = self.header(node, body);
        definition.doc = body.and_then(|body| self.docstring(body));
        definition.visibility = visibility(name);
        definition.test = name.starts_with("Test");
        definition.entry = self.is_registered(&self.decorator_names(&decorators));
        let is_test = definition.test;
        let class = self.scopes.define(definition);

        let arguments = field(node, "superclasses")
            .map(named_children)
            .unwrap_or_default();
        let mut bases = Vec::new();
        for argument in &arguments {
            let (class, parameters) = match argument.kind() {
                "subscript" => (field(*argument, "value"), Some(*argument)),
                "identifier" | "attribute" => (Some(*argument), None),
                _ => (None, None),
            };
            if let Some((class, path)) = class.and_then(|class| Some((class, self.path(class)?))) {
                bases.push((class, path, parameters));
            }
        }
        let extended = bases
            .iter()
            .find(|(_, path, _)| !MARKER_BASES.contains(&last_segment(path)));
        let base = extended.map(|(_, path, _)| self.scopes.builder.intern(path));
        if bases
            .iter()
            .any(|(_, path, _)| path.ends_with("Enum") || path.ends_with("Flag"))
        {
            self.enums.insert(class);
        }
        let owner = self.scopes.builder.intern(name);
        let context = self.scopes.context();
        self.enter(Context {
            symbol: Some(class),
            owner: Some(owner),
            owner_symbol: Some(class),
            base,
            local: true,
            constructor: false,
            test: context.test || is_test,
            module: context.module,
        });
        self.declare_type_parameters(field(node, "type_parameters"));
        self.queue(body);
        for (class, path, parameters) in &bases {
            self.refer_path(*class, path, ReferenceKind::Implement, None);
            if let Some(subscript) = parameters {
                let parameters = named_children(*subscript).into_iter().skip(1).rev();
                self.steps.extend(parameters.map(Step::Type));
            }
        }
        // What is left are calls that build a base, and keywords such as `metaclass`.
        let others = arguments.into_iter().filter(|argument| {
            !bases
                .iter()
                .any(|(class, _, subscript)| class == argument || *subscript == Some(*argument))
        });
        self.queue_all(others.collect());
        self.queue(field(node, "type_parameters"));
        self.queue_all(decorators);
    }

    /// The source from the keyword up to the body, without the colon.
    fn header(&self, node: Node<'t>, body: Option<Node<'t>>) -> std::ops::Range<usize> {
        let start = node.start_byte();
        let end = body.map_or(node.end_byte(), |body| body.start_byte());
        let text = self.scopes.source.get(start..end).unwrap_or_default();
        let text = text.trim_end();
        start..start + text.strip_suffix(':').unwrap_or(text).len()
    }

    fn docstring(&self, body: Node<'t>) -> Option<&'s str> {
        let statement = body
            .named_child(0)
            .filter(|statement| statement.kind() == "expression_statement")?;
        let string = statement
            .named_child(0)
            .filter(|string| string.kind() == "string")?;
        string
            .named_child(1)
            .filter(|content| content.kind() == "string_content")
            .map(|content| self.text(content))
    }

    /// The last segment of each decorator's name.
    fn decorator_names(&self, decorators: &[Node<'t>]) -> Vec<&'s str> {
        decorators
            .iter()
            .filter_map(|decorator| {
                let expression = decorator.named_child(0)?;
                let function = if expression.kind() == "call" {
                    field(expression, "function")?
                } else {
                    expression
                };
                Some(last_segment(self.text(function)).trim())
            })
            .collect()
    }

    /// An unknown decorator may hand the definition to a framework.
    fn is_registered(&self, decorator_names: &[&str]) -> bool {
        decorator_names
            .iter()
            .any(|name| !PLAIN_DECORATORS.contains(name))
    }

    fn declare_type_parameters(&mut self, parameters: Option<Node<'t>>) {
        for parameter in parameters.map(named_children).unwrap_or_default() {
            let mut name = parameter;
            while name.kind() != "identifier" {
                match name.named_child(0) {
                    Some(inner) => name = inner,
                    None => break,
                }
            }
            let name = self.text(name);
            self.scopes
                .declare(name, Binding::Local(self.scopes.unknown));
        }
    }

    /// `type Name[T] = ..`
    pub(super) fn define_type_alias(&mut self, node: Node<'t>) {
        let Some((left, right)) = field(node, "left").zip(field(node, "right")) else {
            return;
        };
        let Some(written) = left.named_child(0) else {
            return;
        };
        let (name_node, parameters) = match written.kind() {
            "generic_type" => (
                written.named_child(0).unwrap_or(written),
                written.named_child(1),
            ),
            _ => (written, None),
        };
        let name = self.text(name_node);
        let mut definition = Definition::new(name, name_node, SymbolKind::TypeAlias, node);
        definition.visibility = visibility(name);
        definition.value_type = Some(self.scopes.intern_line(self.text(right)));
        let symbol = Some(self.scopes.define(definition));
        self.enter(Context {
            symbol,
            local: true,
            ..self.scopes.context()
        });
        self.declare_type_parameters(parameters);
        self.queue_type(Some(right));
    }

    pub(super) fn assignment(&mut self, node: Node<'t>) {
        let Some(left) = field(node, "left") else {
            return self.queue_children(node);
        };
        let mut right = field(node, "right");
        let mut lefts = vec![left];
        // `a = b = value`
        while let Some(inner) = right.filter(|right| right.kind() == "assignment") {
            lefts.extend(field(inner, "left"));
            right = field(inner, "right");
        }
        let annotation = field(node, "type");
        let value = match (annotation, right) {
            (Some(written), _) => self.scopes.written(self.text(written)),
            (None, Some(right)) => self.type_of(right),
            (None, None) => self.scopes.unknown,
        };
        let level = self.level();
        let mut first = None;
        let mut assigned = Vec::new();
        let mut targets = Vec::new();
        for left in lefts {
            targets.extend(self.targets(left, value));
        }
        for (target, value) in targets {
            let symbol = if target.kind() == "identifier" && level != Level::Function {
                self.define_variable(node, target, value, level, annotation, right)
            } else {
                // `x = None` only resets a name whose type is known.
                let resets = value == self.scopes.unknown
                    && right.is_some_and(|right| right.kind() == "none");
                if !resets || !self.scopes.is_local(self.text(target)) {
                    assigned.push(Step::Assign {
                        target,
                        value,
                        statement: node,
                    });
                }
                None
            };
            first = first.or(symbol);
        }
        self.steps.extend(assigned.into_iter().rev());
        if level == Level::Module && first.is_some() {
            self.enter(Context {
                symbol: first,
                local: true,
                ..self.scopes.context()
            });
        }
        self.queue(right);
        self.queue_type(annotation);
    }

    /// Defines a module variable, a class field or an enum member on its first assignment.
    fn define_variable(
        &mut self,
        statement: Node<'t>,
        target: Node<'t>,
        value: ExprId,
        level: Level,
        annotation: Option<Node<'t>>,
        right: Option<Node<'t>>,
    ) -> Option<u32> {
        let name = self.text(target);
        let name_id = self.scopes.builder.intern(name);
        let context = self.scopes.context();
        let class = context.owner_symbol.filter(|_| level == Level::Class);
        let is_new = match class {
            Some(class) => self.fields.insert((class, name_id)),
            None => !self.scopes.is_local(name) && self.variables.insert(name_id),
        };
        if !is_new {
            self.refer_bare(target, ReferenceKind::Write, None);
            return None;
        }
        let mut definition = Definition::new(name, target, SymbolKind::Variable, statement);
        definition.visibility = visibility(name);
        definition.value_type = self.scopes.written_name(value);
        definition.entry = is_dunder(name);
        if let Some(class) = class {
            definition.owner = context.owner;
            definition.kind = if self.enums.contains(&class) {
                SymbolKind::Variant
            } else {
                SymbolKind::Field
            };
        } else if let Some(lambda) = right.filter(|right| right.kind() == "lambda") {
            definition.kind = SymbolKind::Function;
            definition.arity = Some(self.arity(lambda, false));
        } else if annotation.is_some_and(|written| last_segment(self.text(written)) == "TypeAlias")
        {
            definition.kind = SymbolKind::TypeAlias;
            definition.value_type = right.map(|right| self.scopes.intern_line(self.text(right)));
        } else if name.chars().any(char::is_uppercase) && !name.chars().any(char::is_lowercase) {
            definition.kind = SymbolKind::Constant;
        }
        Some(self.scopes.define(definition))
    }
}

fn decorators(whole: Node<'_>) -> Vec<Node<'_>> {
    if whole.kind() != "decorated_definition" {
        return Vec::new();
    }
    named_children(whole)
        .into_iter()
        .filter(|part| part.kind() == "decorator")
        .collect()
}
