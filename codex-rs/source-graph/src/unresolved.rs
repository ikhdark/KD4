//! Owns what the sources name although nothing declares it, which no build of them can accept.

use std::collections::BTreeSet;
use std::collections::HashSet;
use std::time::Instant;

use serde::Serialize;

use crate::facts::FieldUse;
use crate::facts::Literal;
use crate::facts::Match;
use crate::facts::Name;
use crate::facts::Reference;
use crate::facts::Shape;
use crate::modules::ModuleId;
use crate::resolve::End;
use crate::resolve::Resolver;
use crate::resolve::Target;
use crate::syntax::POINTERS;
use crate::types::Types;

/// The kinds of names that can be missing.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Neither a dependency nor anything in scope.
    Crate,
    /// The module or enum on the way does not declare it.
    Name,
    ModuleFile,
    Field,
    /// A struct expression or pattern leaves out fields.
    MissingFields,
    /// A `match` leaves out variants.
    MissingVariants,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct Unresolved {
    /// Relative to the workspace, with forward slashes.
    pub file: String,
    pub line: u32,
    pub kind: Kind,
    pub name: String,
    pub detail: String,
    /// The file that would have to declare it.
    pub declares: Option<String>,
}

pub(crate) struct Finder<'a> {
    pub(crate) resolver: &'a Resolver<'a>,
    types: Types<'a>,
    /// The workspace has a type of its own that is called like a pointer of the standard library.
    has_own_pointer: bool,
    found: BTreeSet<Unresolved>,
}

impl<'a> Finder<'a> {
    /// None if the deadline passes first.
    pub(crate) fn all(resolver: &'a Resolver<'a>, deadline: Instant) -> Option<Vec<Unresolved>> {
        let types = Types::new(resolver.modules);
        let has_own_pointer = types.has_any(POINTERS);
        let mut finder = Self { resolver, types, has_own_pointer, found: BTreeSet::new() };
        for id in 0..resolver.modules.modules.len() as ModuleId {
            if Instant::now() >= deadline {
                return None;
            }
            finder.module(id);
        }
        Some(finder.found.into_iter().collect())
    }

    fn module(&mut self, id: ModuleId) {
        let resolver = self.resolver;
        let (module, facts) = (resolver.modules.module(id), resolver.facts(id));
        if !module.is_certain {
            return;
        }
        for (name, line) in &module.missing {
            self.add(id, *line, Kind::ModuleFile, name.to_string(), "no file holds this module".into(), None);
        }
        let has_tests = resolver.modules.crates[module.owner as usize].has_tests;
        let is_here = |scope: u32, is_test: bool| facts.scope(scope).module == module.scope && (has_tests || !is_test);
        for reference in facts.references.iter().filter(|reference| reference.is_certain && is_here(reference.scope, reference.is_test)) {
            self.reference(id, reference);
        }
        for literal in facts.literals.iter().filter(|literal| is_here(literal.scope, literal.is_test)) {
            self.literal(id, literal);
        }
        for field_use in facts.field_uses.iter().filter(|field_use| is_here(field_use.scope, field_use.is_test)) {
            self.field_use(id, field_use);
        }
        for coverage in facts.matches.iter().filter(|coverage| is_here(coverage.scope, coverage.is_test)) {
            self.coverage(id, coverage);
        }
    }

    fn add(&mut self, module: ModuleId, line: u32, kind: Kind, name: String, detail: String, declares: Option<String>) {
        let file = self.file(module);
        self.found.insert(Unresolved { file, line, kind, name, detail, declares });
    }

    fn file(&self, module: ModuleId) -> String {
        let file = self.resolver.modules.module(module).file;
        crate::relative(&self.resolver.workspace.root, &self.resolver.modules.files[file as usize].path)
    }

    fn reference(&mut self, id: ModuleId, reference: &Reference) {
        let path = &reference.path;
        // A lone name can come from a macro, or belong to a local value.
        if path.len() < 2 {
            return;
        }
        let resolver = self.resolver;
        let route = resolver.follow(id, reference.scope, path, reference.is_import);
        let End::Missing(at) = route.end else {
            return;
        };
        let name = path.join("::");
        let segment = &path[at];
        if route.reached.is_empty() {
            let package = resolver.package(id);
            let manifest = crate::relative(&resolver.workspace.root, &package.manifest());
            let offer = if resolver.workspace.offered.contains(&**segment) { ", although [workspace.dependencies] offers it" } else { "" };
            let detail = format!("`{segment}` is neither in scope nor a dependency in {manifest}{offer}");
            return self.add(id, reference.line, Kind::Crate, name, detail, Some(manifest));
        }
        let (place, declares) = match route.reached[0] {
            Target::Module(module) => (resolver.modules.path(resolver.workspace, module), Some(self.file(module))),
            Target::Item(item) => (format!("enum {}", resolver.item(item).name), Some(self.file(item.module))),
            _ => return,
        };
        self.add(id, reference.line, Kind::Name, name, format!("{place} has no `{segment}`"), declares);
    }

    fn literal(&mut self, id: ModuleId, literal: &Literal) {
        let Some((owner, fields)) = self.resolver.fields(id, literal.scope, &literal.path) else {
            return;
        };
        let item = self.resolver.item(owner);
        // `Self` and a renamed import mean different types in different places.
        let name = match (&item.shape, literal.path.last()) {
            (Shape::Enum(_), Some(variant)) => format!("{}::{variant}", item.name),
            _ => item.name.to_string(),
        };
        let declares = self.file(owner.module);
        for field in literal.fields.iter().filter(|field| !fields.iter().any(|known| known.name == **field)) {
            let detail = format!("`{name}` has no field `{field}`");
            self.add(id, literal.line, Kind::Field, format!("{name}.{field}"), detail, Some(declares.clone()));
        }
        let left_out = fields.iter().filter(|field| !field.is_conditional && !literal.fields.contains(&field.name));
        let left_out = left_out.map(|field| &*field.name).collect::<Vec<_>>();
        if literal.is_complete && !left_out.is_empty() {
            let what = if literal.is_pattern { "pattern" } else { "expression" };
            let detail = format!("`{name}` {what} leaves out {}", listed(&left_out));
            self.add(id, literal.line, Kind::MissingFields, name, detail, Some(declares));
        }
    }

    fn field_use(&mut self, id: ModuleId, field_use: &FieldUse) {
        if field_use.is_given_to_macro && self.resolver.macros.has_own_value_macros {
            return;
        }
        let (mut module, mut scope, mut held) = (id, field_use.scope, &field_use.owner);
        for name in &field_use.fields {
            if held.is_wrapped && self.has_own_pointer {
                return;
            }
            let Some((owner, fields)) = self.resolver.fields(module, scope, &held.path) else {
                return;
            };
            let item = self.resolver.item(owner);
            let Some(field) = fields.iter().find(|field| field.name == *name) else {
                // The field can belong to what the type dereferences to.
                let home = self.resolver.modules.module(owner.module).owner;
                let can_implement = |name: &Name| self.resolver.macros.can_implement(home, name);
                if !item.is_plain || self.types.can_dereference(&item.name, can_implement) {
                    return;
                }
                let detail = format!("`{}` has no field `{name}`", item.name);
                let declares = self.file(owner.module);
                return self.add(id, field_use.line, Kind::Field, format!("{}.{name}", item.name), detail, Some(declares));
            };
            let Some(next) = &field.held else {
                return;
            };
            (module, scope, held) = (owner.module, owner.scope, next);
        }
    }

    fn coverage(&mut self, id: ModuleId, coverage: &Match) {
        let mut owner = None;
        let mut named = HashSet::new();
        for arm in &coverage.arms {
            let route = self.resolver.follow(id, coverage.scope, arm, false);
            let (End::Complete, [Target::Variant(item, at)]) = (route.end, &route.reached[..]) else {
                return;
            };
            if *owner.get_or_insert(*item) != *item {
                return;
            }
            named.insert(*at as usize);
        }
        let Some(item) = owner.map(|owner| (owner, self.resolver.item(owner))) else {
            return;
        };
        let (owner, Shape::Enum(variants)) = (item.0, &item.1.shape) else {
            return;
        };
        let left_out = variants.iter().enumerate().filter(|(at, variant)| {
            !variant.is_conditional && !named.contains(at) && self.types.have_values(&variant.mentions)
        });
        let left_out = left_out.map(|(_, variant)| &*variant.name).collect::<Vec<&str>>();
        if !left_out.is_empty() {
            let detail = format!("match on `{}` has no arm for {}", item.1.name, listed(&left_out));
            let declares = self.file(owner.module);
            self.add(id, coverage.line, Kind::MissingVariants, item.1.name.to_string(), detail, Some(declares));
        }
    }
}

const MAX_LISTED: usize = 6;

fn listed(names: &[&str]) -> String {
    let shown = names.iter().take(MAX_LISTED).map(|name| format!("`{name}`")).collect::<Vec<_>>().join(", ");
    match names.len().saturating_sub(MAX_LISTED) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}
