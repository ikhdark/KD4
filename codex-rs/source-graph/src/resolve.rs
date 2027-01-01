//! Owns what a path in the sources leads to: a declaration, nothing, or something that cannot be told.
//!
//! "Nothing" is only answered when every place that could declare the name was read completely. Whatever
//! cannot be told wins over what was found further out, because the inner meaning hides the outer one.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::facts::FILE_SCOPE;
use crate::facts::Facts;
use crate::facts::Field;
use crate::facts::Import;
use crate::facts::Item;
use crate::facts::Name;
use crate::facts::Presence;
use crate::facts::Shape;
use crate::facts::Visibility;
use crate::macros::WorkspaceMacros;
use crate::manifest::Package;
use crate::manifest::Workspace;
use crate::modules::ModuleId;
use crate::modules::Modules;

const PRIMITIVES: &[&str] = &[
    "bool", "char", "f16", "f32", "f64", "f128", "i8", "i16", "i32", "i64", "i128", "isize", "str", "u8", "u16", "u32",
    "u64", "u128", "usize",
];
/// Crates of the toolchain, and names that every module has without an import.
const GIVEN: &[&str] = &[
    "alloc", "core", "proc_macro", "std", "test",
    "AsMut", "AsRef", "AsyncFn", "AsyncFnMut", "AsyncFnOnce", "Box", "Clone", "Copy", "Debug", "Default",
    "DoubleEndedIterator", "Drop", "Eq", "Err", "ExactSizeIterator", "Extend", "Fn", "FnMut", "FnOnce", "From",
    "FromIterator", "Future", "Hash", "Into", "IntoFuture", "IntoIterator", "Iterator", "None", "Ok", "Option", "Ord",
    "PartialEq", "PartialOrd", "Result", "Send", "Sized", "Some", "String", "Sync", "ToOwned", "ToString", "TryFrom",
    "TryInto", "Unpin", "Vec",
];
const MAX_TRAIL: usize = 64;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct ItemId {
    /// One module that holds it. A file of several crates holds the same item in each.
    pub(crate) module: ModuleId,
    pub(crate) scope: u32,
    pub(crate) index: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Target {
    Module(ModuleId),
    Item(ItemId),
    Variant(ItemId, u32),
    /// Something outside the checkout, or something that the sources do not show.
    Outside,
}

#[derive(Clone, Debug)]
pub(crate) enum Answer {
    Found(Vec<Target>),
    Unknown,
    Missing,
}

impl Answer {
    /// What was found stays possible beside what cannot be told, so nothing that follows can be missing from it.
    fn of(mut found: Vec<Target>, is_unknown: bool) -> Self {
        match (found.is_empty(), is_unknown) {
            (true, true) => Self::Unknown,
            (true, false) => Self::Missing,
            (false, true) => {
                found.push(Target::Outside);
                Self::Found(found)
            }
            (false, false) => Self::Found(found),
        }
    }
}

/// How far a path leads.
pub(crate) struct Route {
    /// What the last segment that was followed means.
    pub(crate) reached: Vec<Target>,
    pub(crate) end: End,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum End {
    Complete,
    Unknown,
    /// Nothing declares the segment at this index.
    Missing(usize),
}

/// Where a question comes from, which decides what it can see.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum View {
    /// The module itself, or one inside it.
    Inside,
    Crate,
    OtherCrate,
}

impl View {
    fn sees(self, presence: Presence) -> bool {
        match self {
            Self::Inside => true,
            Self::Crate => presence.visibility != Visibility::Private,
            Self::OtherCrate => presence.visibility == Visibility::Public,
        }
    }
}

pub(crate) struct Resolver<'a> {
    pub(crate) workspace: &'a Workspace,
    pub(crate) modules: &'a Modules,
    libraries: HashMap<&'a std::path::Path, ModuleId>,
    pub(crate) macros: WorkspaceMacros<'a>,
    known: RefCell<HashMap<(ModuleId, u32, View), Answers>>,
}

type Answers = HashMap<Name, Answer>;

/// A name in one scope of a module's file.
type Key = (ModuleId, u32, View, Name);

/// One question on its way through the imports, which can lead in circles.
struct Trail {
    open: Vec<Key>,
    /// Answers that left out a module which is still open, with the lowest one of these.
    partial: HashMap<Key, (Answer, usize)>,
    /// The lowest open module that the current answer left out.
    lowest: usize,
}

impl Trail {
    fn new() -> Self {
        Self { open: Vec::new(), partial: HashMap::new(), lowest: usize::MAX }
    }
}

impl<'a> Resolver<'a> {
    pub(crate) fn new(workspace: &'a Workspace, modules: &'a Modules) -> Self {
        let libraries = modules.crates.iter().filter(|owner| owner.is_library && !owner.is_macro)
            .map(|owner| (&*workspace.packages[owner.package as usize].directory, owner.root)).collect();
        Self { workspace, modules, libraries, macros: WorkspaceMacros::new(modules), known: RefCell::default() }
    }

    pub(crate) fn item(&self, id: ItemId) -> &'a Item {
        &self.modules.facts(id.module).scope(id.scope).items[id.index as usize]
    }

    pub(crate) fn package(&self, module: ModuleId) -> &'a Package {
        let owner = &self.modules.crates[self.modules.module(module).owner as usize];
        &self.workspace.packages[owner.package as usize]
    }


    /// Follow a path that stands in the given scope of a module's file.
    pub(crate) fn follow(&self, module: ModuleId, scope: u32, path: &[Name], is_import: bool) -> Route {
        self.walk(module, scope, path, is_import, &mut Trail::new())
    }

    fn walk(&self, module: ModuleId, scope: u32, path: &[Name], is_import: bool, trail: &mut Trail) -> Route {
        let (mut reached, mut at) = match self.start(module, scope, path, is_import, trail) {
            Ok(start) => start,
            Err(end) => return Route { reached: Vec::new(), end },
        };
        while let Some(name) = path.get(at) {
            match self.step(&reached, name, is_import, trail) {
                Answer::Found(next) => reached = next,
                Answer::Unknown => return Route { reached, end: End::Unknown },
                // `str::from_utf8` means the type where a module `str` does not have the name.
                Answer::Missing if at == 1 && PRIMITIVES.contains(&&*path[0]) => return Route { reached, end: End::Unknown },
                Answer::Missing => return Route { reached, end: End::Missing(at) },
            }
            at += 1;
        }
        Route { reached, end: End::Complete }
    }

    fn root(&self, module: ModuleId) -> ModuleId {
        self.modules.crates[self.modules.module(module).owner as usize].root
    }

    /// What the head of a path means, and how many segments that took.
    fn start(&self, module: ModuleId, scope: u32, path: &[Name], is_import: bool, trail: &mut Trail) -> Result<(Vec<Target>, usize), End> {
        let first = path.first().ok_or(End::Unknown)?;
        match &**first {
            "crate" => Ok((vec![Target::Module(self.root(module))], 1)),
            "self" | "super" => {
                let mut at = (module, usize::from(&**first == "self"));
                while path.get(at.1).is_some_and(|name| &**name == "super") {
                    at = (self.modules.module(at.0).parent.ok_or(End::Unknown)?, at.1 + 1);
                }
                Ok((vec![Target::Module(at.0)], at.1))
            }
            "Self" => {
                let owner = self.modules.facts(module).scope(scope).self_type.as_ref().filter(|_| !is_import).ok_or(End::Unknown)?;
                let route = self.walk(module, owner.scope, &owner.path, false, trail);
                if route.end == End::Complete { Ok((route.reached, 1)) } else { Err(End::Unknown) }
            }
            "" => {
                let name = path.get(1).ok_or(End::Unknown)?;
                match self.external(module, name) {
                    Some(target) => Ok((vec![target], 2)),
                    None => Err(self.without_crate(module, name, 1)),
                }
            }
            _ => {
                let facts = self.modules.facts(module);
                let external = self.external(module, first);
                let mut around = Some(scope);
                while let Some(scope) = around {
                    match self.member(module, scope, View::Inside, first, trail) {
                        // `use regex::{regex, Regex};` names the crate and declares a macro of the same name.
                        Answer::Found(mut targets) => {
                            targets.extend(external);
                            return Ok((targets, 1));
                        }
                        // Whatever it is, it hides what the places further out have.
                        Answer::Unknown => return Err(End::Unknown),
                        Answer::Missing => {}
                    }
                    around = facts.scope(scope).parent.filter(|_| facts.scope(scope).module != scope);
                }
                if let Some(target) = external {
                    Ok((vec![target], 1))
                } else if GIVEN.contains(&&**first) || PRIMITIVES.contains(&&**first) {
                    Ok((vec![Target::Outside], 1))
                } else {
                    Err(self.without_crate(module, first, 0))
                }
            }
        }
    }

    /// Whether a name that is no known crate can still be one.
    fn without_crate(&self, module: ModuleId, name: &str, at: usize) -> End {
        // A macro at the root can declare an `extern crate`, and a crate can be called unlike its package.
        let is_open = self.macros.can_hold(self.modules.facts(self.root(module)).scope(FILE_SCOPE), name);
        if is_open || self.package(module).may_offer(name) { End::Unknown } else { End::Missing(at) }
    }

    /// A crate that the package can name.
    fn external(&self, module: ModuleId, name: &str) -> Option<Target> {
        let package = self.package(module);
        // `extern crate alloc as name;` at the root names the crate for all of the code.
        let root = self.modules.facts(self.root(module)).scope(FILE_SCOPE);
        if root.by_name.get(name).into_iter().flatten().any(|index| matches!(root.items[*index as usize].shape, Shape::Crate)) {
            return Some(Target::Outside);
        }
        let directory = match package.dependencies.get(name) {
            Some(dependency) => dependency.directory.as_deref(),
            None if package.library().is_some_and(|library| library.name == name) => Some(&*package.directory),
            None if matches!(name, "std" | "core" | "alloc" | "proc_macro" | "test") => None,
            None => return None,
        };
        let library = directory.and_then(|directory| self.libraries.get(directory));
        Some(library.map_or(Target::Outside, |root| Target::Module(*root)))
    }

    fn step(&self, from: &[Target], name: &Name, is_import: bool, trail: &mut Trail) -> Answer {
        let mut found = Vec::new();
        let mut is_unknown = false;
        for target in from {
            match *target {
                Target::Module(module) => match self.member(module, self.modules.module(module).scope, View::Inside, name, trail) {
                    Answer::Found(targets) => found.extend(targets),
                    Answer::Unknown => is_unknown = true,
                    Answer::Missing => {}
                },
                Target::Item(id) => match &self.item(id).shape {
                    Shape::Enum(variants) => match variants.iter().position(|variant| variant.name == *name) {
                        Some(at) => {
                            found.push(Target::Variant(id, at as u32));
                            is_unknown |= variants[at].is_conditional;
                        }
                        // Code can also name what an implementation adds to the type.
                        None => is_unknown |= !is_import,
                    },
                    _ => is_unknown = true,
                },
                Target::Variant(..) | Target::Outside => is_unknown = true,
            }
        }
        Answer::of(found, is_unknown)
    }

    /// What a module or block offers under a name, whether it declares it or takes it from elsewhere.
    fn member(&self, module: ModuleId, scope: u32, view: View, name: &Name, trail: &mut Trail) -> Answer {
        if let Some(answer) = self.known.borrow().get(&(module, scope, view)).and_then(|names| names.get(name)) {
            return answer.clone();
        }
        let key = (module, scope, view, name.clone());
        // An import that leads back here adds nothing to what the other places say.
        if let Some(at) = trail.open.iter().position(|open| *open == key) {
            trail.lowest = trail.lowest.min(at);
            return Answer::Missing;
        }
        if let Some((answer, lowest)) = trail.partial.get(&key) {
            trail.lowest = trail.lowest.min(*lowest);
            return answer.clone();
        }
        let depth = trail.open.len();
        if depth == MAX_TRAIL {
            trail.lowest = 0;
            return Answer::Unknown;
        }
        trail.open.push(key.clone());
        let before = std::mem::replace(&mut trail.lowest, usize::MAX);
        let answer = self.in_scope(module, scope, view, name, trail);
        trail.open.pop();
        // What counted on this module being open says nothing about it from now on.
        trail.partial.retain(|_, (_, lowest)| *lowest < depth);
        let lowest = trail.lowest;
        if lowest >= depth {
            self.known.borrow_mut().entry((module, scope, view)).or_default().insert(key.3, answer.clone());
            trail.lowest = before;
        } else {
            // Inside a circle of imports, the answer depends on where the question started.
            trail.partial.insert(key, (answer.clone(), lowest));
            trail.lowest = before.min(lowest);
        }
        answer
    }

    fn in_scope(&self, module: ModuleId, scope: u32, view: View, name: &Name, trail: &mut Trail) -> Answer {
        let facts = self.modules.facts(module);
        let here = facts.scope(scope);
        let mut found = Vec::new();
        let mut is_unknown = false;
        // A scope has one type or module of a name, so what a macro adds cannot be another one.
        let mut is_settled = false;
        // What only some builds have, or what the asker cannot see, leaves the name to other declarations.
        let is_doubtful = |presence: Presence| !presence.is_certain || !view.sees(presence);
        for index in here.by_name.get(name).into_iter().flatten() {
            let item = &here.items[*index as usize];
            if matches!(item.shape, Shape::Parameter | Shape::Crate) {
                return Answer::Unknown;
            }
            is_unknown |= is_doubtful(item.presence);
            is_settled |= item.is_type && item.presence.is_certain;
            found.push(Target::Item(ItemId { module, scope, index: *index }));
        }
        let tree = self.modules.module(module);
        let is_module = tree.scope == scope;
        if is_module {
            for child in tree.children.get(name).into_iter().flatten() {
                let presence = self.modules.module(*child).presence;
                is_unknown |= is_doubtful(presence);
                is_settled |= presence.is_certain;
                found.push(Target::Module(*child));
            }
            is_unknown |= !is_settled && tree.parent.is_none() && self.macros.exports(tree.owner, name);
        }
        is_unknown |= !is_settled && self.macros.can_hold(here, name);
        // A module whose file is missing, or one inside a block.
        is_unknown |= here.modules.iter().any(|declared| declared.name == *name) && (!is_module || !tree.children.contains_key(name));
        for import in here.imports.iter().filter(|import| import.binding.as_ref() == Some(name)) {
            is_unknown |= is_doubtful(import.presence);
            let route = self.walk(module, scope, &import.path, true, trail);
            if route.end == End::Complete { found.extend(route.reached) } else { is_unknown |= !is_circle(import, name) }
        }
        // A declaration hides what the globs have, also one that cannot be told.
        if !found.is_empty() {
            return Answer::of(found, is_unknown);
        }
        if is_unknown {
            return Answer::Unknown;
        }
        for import in here.imports.iter().filter(|import| import.is_glob) {
            let route = self.walk(module, scope, &import.path, true, trail);
            if route.end != End::Complete {
                is_unknown = true;
                continue;
            }
            match self.through_glob(module, &route.reached, name, trail) {
                Answer::Missing => {}
                Answer::Unknown => is_unknown = true,
                Answer::Found(targets) => {
                    is_unknown |= is_doubtful(import.presence);
                    found.extend(targets);
                }
            }
        }
        // Any module of the crate can hold a macro that exports another one, which then stands at the root.
        is_unknown |= found.is_empty() && is_module && tree.parent.is_none() && self.macros.can_export(tree.owner);
        Answer::of(found, is_unknown)
    }

    /// What a glob in a module takes from the modules and enums that it names.
    fn through_glob(&self, module: ModuleId, from: &[Target], name: &Name, trail: &mut Trail) -> Answer {
        let mut found = Vec::new();
        let mut is_unknown = false;
        for target in from {
            let answer = match *target {
                Target::Module(other) => {
                    let view = self.view(module, other);
                    self.member(other, self.modules.module(other).scope, view, name, trail)
                }
                _ => self.step(&[*target], name, true, trail),
            };
            match answer {
                Answer::Found(targets) => found.extend(targets),
                Answer::Unknown => is_unknown = true,
                Answer::Missing => {}
            }
        }
        Answer::of(found, is_unknown)
    }

    fn view(&self, from: ModuleId, other: ModuleId) -> View {
        let mut at = Some(from);
        while let Some(module) = at {
            if module == other {
                return View::Inside;
            }
            at = self.modules.module(module).parent;
        }
        if self.modules.module(from).owner == self.modules.module(other).owner { View::Crate } else { View::OtherCrate }
    }

    /// The one struct or variant with named fields that a path means.
    pub(crate) fn fields(&self, module: ModuleId, scope: u32, path: &[Name]) -> Option<(ItemId, &'a [Field])> {
        let route = self.walk(module, scope, path, false, &mut Trail::new());
        let [target] = route.reached[..] else {
            return None;
        };
        if route.end != End::Complete {
            return None;
        }
        match target {
            Target::Item(id) => match &self.item(id).shape {
                Shape::Fields(fields) => Some((id, fields)),
                _ => None,
            },
            Target::Variant(id, at) => match &self.item(id).shape {
                Shape::Enum(variants) => Some((id, variants.get(at as usize)?.fields.as_deref()?)),
                _ => None,
            },
            _ => None,
        }
    }

    pub(crate) fn facts(&self, module: ModuleId) -> &'a Facts {
        self.modules.facts(module)
    }
}

/// `use serde::serde;` asks for the name that it declares. `use name;` does so too, but it can also mean a macro
/// that is in scope by the order of the text.
fn is_circle(import: &Import, name: &Name) -> bool {
    import.path.len() > 1 && import.path.first() == Some(name)
}
