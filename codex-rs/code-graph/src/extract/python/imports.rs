//! Reads Python import statements.

use tree_sitter::Node;

use super::Walker;
use crate::extract::tree::field;
use crate::extract::tree::named_children;

impl<'t, 's> Walker<'t, 's, '_> {
    /// `import a.b` and `import a.b as c`.
    pub(super) fn import_statement(&mut self, node: Node<'t>) {
        for name in named_children(node) {
            match name.kind() {
                "aliased_import" => {
                    if let Some((module, alias)) = field(name, "name").zip(field(name, "alias")) {
                        self.add_import(name, self.text(module), self.text(alias), None);
                    }
                }
                "dotted_name" => {
                    let module = self.text(name);
                    // `import a.b` loads `a.b` and binds `a`.
                    let bound = module.split('.').next().unwrap_or(module);
                    self.add_import(name, bound, bound, None);
                    if bound != module {
                        self.add_import(name, module, "", None);
                    }
                }
                _ => {}
            }
        }
    }

    /// `from a import b as c, d` and `from a import *`.
    pub(super) fn import_from(&mut self, node: Node<'t>) {
        let Some(module) = field(node, "module_name") else {
            return;
        };
        let source = self.text(module);
        for name in named_children(node) {
            match name.kind() {
                _ if name == module => {}
                "wildcard_import" => {
                    self.scopes
                        .import_all(node, source, !self.scopes.context().local)
                }
                "aliased_import" => {
                    if let Some((item, alias)) = field(name, "name").zip(field(name, "alias")) {
                        self.add_import(name, source, self.text(alias), Some(self.text(item)));
                    }
                }
                "dotted_name" => {
                    self.add_import(name, source, self.text(name), Some(self.text(name)))
                }
                _ => {}
            }
        }
    }

    /// Other files can import whatever a module imports at its own level.
    fn add_import(&mut self, at: Node<'t>, source: &str, alias: &str, item: Option<&str>) {
        if self.scopes.context().local {
            self.scopes.import(at, source, alias, item);
        } else {
            self.scopes.export_alias(at, source, alias, item);
        }
    }

    /// The names that an import statement binds.
    pub(super) fn imported_names(&self, statement: Node<'t>) -> Vec<&'s str> {
        let module = field(statement, "module_name");
        named_children(statement)
            .into_iter()
            .filter(|name| Some(*name) != module)
            .filter_map(|name| match name.kind() {
                "aliased_import" => field(name, "alias").map(|alias| self.text(alias)),
                "dotted_name" => self.text(name).split('.').next(),
                _ => None,
            })
            .collect()
    }
}
