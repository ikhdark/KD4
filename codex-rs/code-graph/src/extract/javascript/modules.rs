//! Reads what a JavaScript file imports and exports, in ES module and CommonJS form.

use tree_sitter::Node;

use super::Exported;
use super::Step;
use super::Variable;
use super::Walker;
use super::bindings::is_function;
use crate::extract::tree::field;
use crate::extract::tree::lexical::Binding;
use crate::extract::tree::lexical::Definition;
use crate::extract::tree::named_children;
use crate::facts::SymbolKind;
use crate::facts::Visibility;

/// The name under which other files find a default export.
const DEFAULT: &str = "default";

/// `require("./m")`, `await import("./m")`, or one property of either.
pub(super) struct ModuleSource<'s> {
    pub(super) source: &'s str,
    pub(super) item: Option<&'s str>,
}

/// The content of a string literal.
pub(super) fn unquoted(text: &str) -> &str {
    let quote = ['"', '\'', '`'];
    text.strip_prefix(quote)
        .and_then(|text| text.strip_suffix(quote))
        .unwrap_or(text)
}

impl<'t, 's> Walker<'t, 's, '_> {
    fn string(&self, node: Node<'t>) -> &'s str {
        unquoted(self.text(node))
    }

    pub(super) fn module_source(&self, value: Node<'t>) -> Option<ModuleSource<'s>> {
        let mut value = self.unwrapped(value, &mut Vec::new());
        let mut item = None;
        if value.kind() == "member_expression" {
            item = Some(self.text(field(value, "property")?));
            value = self.unwrapped(field(value, "object")?, &mut Vec::new());
        }
        if value.kind() == "await_expression" {
            value = self.unwrapped(value.named_child(0)?, &mut Vec::new());
        }
        if value.kind() != "call_expression" {
            return None;
        }
        let function = field(value, "function")?;
        let loads = match function.kind() {
            "import" => true,
            "identifier" => {
                self.text(function) == "require" && self.scopes.lookup("require").is_none()
            }
            _ => false,
        };
        let name = field(value, "arguments")
            .filter(|_| loads)?
            .named_child(0)?;
        let literal = name.kind() == "string"
            || (name.kind() == "template_string" && !self.text(name).contains("${"));
        literal.then(|| ModuleSource {
            source: self.string(name),
            item,
        })
    }

    /// `const name = require("./m")` and its destructured forms.
    pub(super) fn bind_module(
        &mut self,
        variable: &Variable<'t>,
        pattern: Node<'t>,
        module: &ModuleSource<'s>,
    ) {
        let local = self.scopes.context().local;
        let unknown = self.scopes.unknown;
        for leaf in self.pattern(pattern, unknown).leaves {
            let alias = self.text(leaf.node);
            if local {
                self.scopes.declare(alias, Binding::Symbol);
            }
            let item = match leaf.key {
                Some(key) => Some(self.string(key)),
                None => module.item,
            };
            if variable.exported {
                self.scopes
                    .export_alias(variable.whole, module.source, alias, item);
            } else {
                self.scopes
                    .import(variable.whole, module.source, alias, item);
            }
        }
    }

    pub(super) fn import_statement(&mut self, node: Node<'t>) {
        let children = named_children(node);
        let clause = children
            .iter()
            .find(|child| matches!(child.kind(), "import_clause" | "import_require_clause"));
        let source =
            field(node, "source").or_else(|| clause.and_then(|clause| field(*clause, "source")));
        let Some(source) = source.map(|source| self.string(source)) else {
            return;
        };
        let Some(clause) = clause else {
            return self.scopes.import(node, source, "", None);
        };
        let whole_module = clause.kind() == "import_require_clause";
        for child in named_children(*clause) {
            match child.kind() {
                "identifier" => {
                    let item = (!whole_module).then_some(DEFAULT);
                    self.scopes.import(child, source, self.text(child), item);
                }
                "namespace_import" => {
                    if let Some(alias) = child.named_child(0) {
                        self.scopes.import(child, source, self.text(alias), None);
                    }
                }
                "named_imports" => {
                    for specifier in named_children(child) {
                        if let Some((name, alias)) = self.specifier(specifier) {
                            self.scopes.import(specifier, source, alias, Some(name));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// The name and the new name of `a` or `a as b`.
    fn specifier(&self, node: Node<'t>) -> Option<(&'s str, &'s str)> {
        let name = self.string(field(node, "name")?);
        let alias = field(node, "alias").map_or(name, |alias| self.string(alias));
        Some((name, alias))
    }

    pub(super) fn export_statement(&mut self, node: Node<'t>) {
        let source = field(node, "source").map(|source| self.string(source));
        if let Some(declaration) = field(node, "declaration") {
            let default = node.child(1).is_some_and(|word| word.kind() == DEFAULT)
                || node.child(2).is_some_and(|word| word.kind() == DEFAULT);
            if default && let Some(name) = field(declaration, "name") {
                self.scopes
                    .export_alias(node, "", DEFAULT, Some(self.text(name)));
            }
            self.declaration(declaration, node, true);
            let children = named_children(node);
            self.queue_all(
                children
                    .into_iter()
                    .filter(|child| child.kind() == "decorator")
                    .collect(),
            );
            return;
        }
        if let Some(value) = field(node, "value") {
            return self.export_whole(node, value);
        }
        let mut exported_any = false;
        for child in named_children(node) {
            match child.kind() {
                "export_clause" => {
                    exported_any = true;
                    for specifier in named_children(child) {
                        if let Some((name, alias)) = self.specifier(specifier) {
                            self.export_name(specifier, source, name, alias);
                        }
                    }
                }
                "namespace_export" => {
                    exported_any = true;
                    if let (Some(source), Some(alias)) = (source, child.named_child(0)) {
                        self.scopes
                            .export_alias(child, source, self.string(alias), None);
                    }
                }
                _ => {}
            }
        }
        if exported_any {
            return;
        }
        if let Some(source) = source {
            self.scopes.import_all(node, source, true);
        } else if node.child(1).is_some_and(|sign| sign.kind() == "=")
            && let Some(value) = node.named_child(0)
        {
            self.export_whole(node, value);
        }
    }

    fn export_name(&mut self, at: Node<'t>, source: Option<&str>, name: &str, alias: &str) {
        match source {
            Some(source) => self.scopes.export_alias(at, source, alias, Some(name)),
            None => {
                let id = self.scopes.builder.intern(name);
                self.exported_names.insert(id);
                if alias != name {
                    self.scopes.export_alias(at, "", alias, Some(name));
                }
            }
        }
    }

    /// `export default value`, `export = value` or `module.exports = value`.
    fn export_whole(&mut self, statement: Node<'t>, value: Node<'t>) {
        let inner = self.unwrapped(value, &mut Vec::new());
        if inner.kind() == "identifier" && !self.scopes.is_local(self.text(inner)) {
            return self.export_name(statement, None, self.text(inner), DEFAULT);
        }
        if is_function(inner) || inner.kind() == "class" {
            let name = field(inner, "name").map_or(DEFAULT, |name| self.text(name));
            if name != DEFAULT {
                self.scopes.export_alias(statement, "", DEFAULT, Some(name));
            }
            return self.export_value(statement, statement, name, value);
        }
        self.export_value(statement, statement, DEFAULT, value);
    }

    /// Makes an exported value a symbol of its own.
    fn export_value(
        &mut self,
        statement: Node<'t>,
        name_node: Node<'t>,
        name: &str,
        value: Node<'t>,
    ) {
        let mut definition = Definition::new(name, name_node, SymbolKind::Constant, statement);
        definition.visibility = Visibility::Public;
        self.define_value(definition, value, None);
    }

    /// Assignments to `exports.name`, `module.exports.name` and `module.exports`.
    pub(super) fn common_js_export(
        &mut self,
        node: Node<'t>,
        left: Node<'t>,
        right: Node<'t>,
    ) -> bool {
        let Some(path) = self.path(left) else {
            return false;
        };
        let name = path
            .strip_prefix("module.exports")
            .or_else(|| path.strip_prefix("exports"));
        match name.map(|name| (name, name.strip_prefix('.'))) {
            Some(("", _)) => self.export_object(node, right),
            Some((_, Some(name))) if !name.contains('.') => {
                // Compilers first write `exports.a = exports.b = void 0`.
                if self.text(right).ends_with("void 0") {
                    return true;
                }
                let at = field(left, "property").unwrap_or(left);
                self.export_property(node, at, name, right);
            }
            _ => return false,
        }
        true
    }

    fn export_property(&mut self, statement: Node<'t>, at: Node<'t>, name: &str, value: Node<'t>) {
        if let Some(module) = self.module_source(value) {
            self.scopes
                .export_alias(statement, module.source, name, module.item);
        } else if value.kind() == "identifier" && !self.scopes.is_local(self.text(value)) {
            self.export_name(statement, None, self.text(value), name);
        } else {
            self.export_value(statement, at, name, value);
        }
    }

    fn export_object(&mut self, statement: Node<'t>, value: Node<'t>) {
        if let Some(module) = self.module_source(value) {
            return match module.item {
                Some(item) => {
                    self.scopes
                        .export_alias(statement, module.source, DEFAULT, Some(item))
                }
                None => self.scopes.import_all(statement, module.source, true),
            };
        }
        let object = self.unwrapped(value, &mut Vec::new());
        if object.kind() == "identifier"
            && let Some(known) = self.objects.get(self.text(object)).copied()
        {
            self.export_named_members(known);
            if self.scopes.is_local(self.text(object)) {
                return;
            }
        }
        if object.kind() != "object" {
            return self.export_whole(statement, value);
        }
        let mut exported = Vec::new();
        for child in named_children(object) {
            match child.kind() {
                "shorthand_property_identifier" if !self.scopes.is_local(self.text(child)) => {
                    let name = self.text(child);
                    self.export_name(child, None, name, name);
                }
                "pair" => match field(child, "key").zip(field(child, "value")) {
                    Some((name, value)) if name.kind() != "computed_property_name" => {
                        exported.push(Step::Exported(Exported {
                            node: child,
                            name,
                            value,
                        }));
                    }
                    _ => self.queue(Some(child)),
                },
                "method_definition" => match field(child, "name") {
                    Some(name) => exported.push(Step::Exported(Exported {
                        node: child,
                        name,
                        value: child,
                    })),
                    None => self.queue(Some(child)),
                },
                "spread_element" => {
                    let module = child
                        .named_child(0)
                        .and_then(|spread| self.module_source(spread));
                    match module {
                        Some(module) => self.scopes.import_all(child, module.source, true),
                        None => self.queue(Some(child)),
                    }
                }
                _ => self.queue(Some(child)),
            }
        }
        self.steps.extend(exported.into_iter().rev());
    }

    /// The functions and values that an exported object only names.
    fn export_named_members(&mut self, object: Node<'t>) {
        for member in named_children(object) {
            let (name, value) = match member.kind() {
                "shorthand_property_identifier" => (Some(member), Some(member)),
                "pair" => (
                    field(member, "key"),
                    field(member, "value").filter(|value| value.kind() == "identifier"),
                ),
                _ => (None, None),
            };
            if let Some((name, value)) = name.zip(value)
                && !self.scopes.is_local(self.text(value))
            {
                self.export_name(member, None, self.text(value), self.string(name));
            }
        }
    }

    pub(super) fn exported_property(&mut self, exported: &Exported<'t>) {
        let name = self.string(exported.name);
        self.export_property(exported.node, exported.name, name, exported.value);
    }
}
