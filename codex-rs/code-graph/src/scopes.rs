//! Module scopes and name lookup: which symbols a written path reaches through
//! modules, imports, re-exports and globs.

use std::collections::HashMap;
use std::collections::HashSet;

use crate::facts::Import;
use crate::graph::Family;
use crate::graph::File;
use crate::graph::Sym;
use crate::packages::Package;

mod file_modules;
mod rust_modules;

pub(crate) type ScopeId = u32;

/// Longest chain of re-exports and globs that one lookup follows.
const MAX_HOPS: u8 = 12;

/// Names looked at for one path. Modules that import everything from each other would
/// otherwise be walked along every route.
const MAX_STEPS: u32 = 2_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Target {
    Symbol(Sym),
    Module(ScopeId),
}

enum Entry {
    Symbol(Sym),
    Module(ScopeId),
    Import(u32),
}

/// One module: a whole file, or an inline Rust module inside one.
struct Scope<'f> {
    file: u32,
    parent: Option<ScopeId>,
    /// Root of the crate the module belongs to. A file-based module is its own root.
    root: ScopeId,
    names: HashMap<&'f str, Vec<Entry>>,
    globs: Vec<u32>,
}

pub(crate) struct Scopes<'f> {
    scopes: Vec<Scope<'f>>,
    /// Scope of each file, then of each inline module path inside it.
    of_file: Vec<HashMap<Box<str>, ScopeId>>,
    /// Library crates by the identifier that paths start with.
    crates: HashMap<String, ScopeId>,
    files: file_modules::FileModules,
}

/// What `build` learns about each file beside its scope.
pub(crate) struct FileModule {
    pub(crate) name: String,
    pub(crate) test: bool,
}

impl<'f> Scopes<'f> {
    pub(crate) fn build(files: &'f [File], packages: &[Package]) -> (Self, Vec<FileModule>) {
        let mut scopes = Self {
            scopes: Vec::new(),
            of_file: files.iter().map(|_| HashMap::new()).collect(),
            crates: HashMap::new(),
            files: file_modules::FileModules::new(files, packages),
        };
        let mut modules = rust_modules::link(&mut scopes, files, packages);
        for (index, file) in files.iter().enumerate() {
            if file.family != Family::Rust {
                scopes.open(index as u32, "", None, None);
                modules[index].name = file_modules::display_name(&file.path, file.family);
            }
        }
        for (index, file) in files.iter().enumerate() {
            scopes.fill(index as u32, file);
        }
        (scopes, modules)
    }

    fn open(&mut self, file: u32, inline: &str, parent: Option<ScopeId>, root: Option<ScopeId>) -> ScopeId {
        if let Some(&known) = self.of_file[file as usize].get(inline) {
            return known;
        }
        let id = self.scopes.len() as ScopeId;
        self.scopes.push(Scope {
            file,
            parent,
            root: root.unwrap_or(id),
            names: HashMap::new(),
            globs: Vec::new(),
        });
        self.of_file[file as usize].insert(inline.into(), id);
        id
    }

    fn add(&mut self, scope: ScopeId, name: &'f str, entry: Entry) {
        self.scopes[scope as usize].names.entry(name).or_default().push(entry);
    }

    /// Put the symbols and imports of a file into the scopes that hold them.
    fn fill(&mut self, index: u32, file: &'f File) {
        let facts = &file.facts;
        for (local, symbol) in facts.symbols.iter().enumerate() {
            let at_module_level = symbol
                .parent
                .is_none_or(|parent| facts.symbols[parent as usize].kind == crate::facts::SymbolKind::Module);
            if symbol.owner.is_some() || !at_module_level || symbol.kind == crate::facts::SymbolKind::Module {
                continue;
            }
            let scope = self.scope_of(index, facts.name(symbol.module));
            self.add(scope, facts.name(symbol.name), Entry::Symbol(file.first_symbol + local as Sym));
        }
        for (position, import) in facts.imports.iter().enumerate() {
            let scope = self.scope_of(index, facts.name(import.module));
            if import.glob {
                self.scopes[scope as usize].globs.push(position as u32);
            } else {
                self.add(scope, facts.name(import.alias), Entry::Import(position as u32));
            }
        }
    }

    /// The scope of an inline module, or of its file when it was not linked.
    pub(crate) fn scope_of(&self, file: u32, inline: &str) -> ScopeId {
        let known = &self.of_file[file as usize];
        known.get(inline).or_else(|| known.get("")).copied().unwrap_or(0)
    }
}

/// Lookups over finished scopes. Each linking thread owns one, so its memo needs no lock.
pub(crate) struct Lookup<'g> {
    pub(crate) scopes: &'g Scopes<'g>,
    pub(crate) files: &'g [File],
    memo: HashMap<(ScopeId, Box<str>), Vec<Target>>,
    active: HashSet<(ScopeId, Box<str>)>,
    steps: u32,
}

/// Finds the members of a type while a path is followed.
pub(crate) trait MemberIndex {
    fn members_named(&self, owner: Sym, name: &str) -> Vec<Sym>;
    /// The type a type alias stands for, as text and the scope it is written in.
    fn alias_target(&self, alias: Sym) -> Option<(String, ScopeId)>;
}

/// Segments of `a::b.c`; both separators occur, since extractors keep the written one.
pub(crate) fn segments(path: &str) -> Vec<&str> {
    path.split("::").flat_map(|part| part.split('.')).filter(|part| !part.is_empty()).collect()
}

impl<'g> Lookup<'g> {
    pub(crate) fn new(scopes: &'g Scopes<'g>, files: &'g [File]) -> Self {
        Self { scopes, files, memo: HashMap::new(), active: HashSet::new(), steps: 0 }
    }

    /// Everything `name` means inside the scope, including imports and globs.
    fn name_within(&mut self, scope: ScopeId, name: &str, members: &dyn MemberIndex, hops: u8) -> Vec<Target> {
        let key = (scope, Box::<str>::from(name));
        if let Some(known) = self.memo.get(&key) {
            return known.clone();
        }
        let scopes = self.scopes;
        let module = &scopes.scopes[scope as usize];
        if self.active.is_empty() {
            self.steps = 0;
        }
        self.steps += 1;
        if hops >= MAX_HOPS || self.steps > MAX_STEPS || !self.active.insert(key.clone()) {
            // `use name::name` asks for the module while the import itself is being followed.
            let declared = module.names.get(name).into_iter().flatten().filter_map(|entry| match entry {
                Entry::Symbol(sym) => Some(Target::Symbol(*sym)),
                Entry::Module(id) => Some(Target::Module(*id)),
                Entry::Import(_) => None,
            });
            return declared.collect();
        }
        let mut found = Vec::new();
        for entry in module.names.get(name).into_iter().flatten() {
            match entry {
                Entry::Symbol(sym) => found.push(Target::Symbol(*sym)),
                Entry::Module(id) => found.push(Target::Module(*id)),
                Entry::Import(position) => {
                    found.extend(self.import(scope, module.file, *position, members, hops + 1));
                }
            }
        }
        if found.is_empty() {
            for position in &module.globs {
                let import = &self.files[module.file as usize].facts.imports[*position as usize];
                for target in self.import_source(scope, module.file, import, members, hops + 1) {
                    match target {
                        Target::Module(id) if id != scope => {
                            found.extend(self.name_within(id, name, members, hops + 1));
                        }
                        Target::Module(_) => {}
                        // `use Kind::*` brings in the variants.
                        Target::Symbol(owner) => {
                            found.extend(members.members_named(owner, name).into_iter().map(Target::Symbol));
                        }
                    }
                }
            }
        }
        found.dedup();
        self.active.remove(&key);
        // A lookup cut short inside a cycle must not decide later ones.
        if self.active.is_empty() || !found.is_empty() {
            self.memo.insert(key, found.clone());
        }
        found
    }

    /// What one import brings into its scope.
    pub(crate) fn import_targets(
        &mut self,
        scope: ScopeId,
        file: u32,
        position: u32,
        members: &dyn MemberIndex,
    ) -> Vec<Target> {
        self.import(scope, file, position, members, 0)
    }

    fn import(
        &mut self,
        scope: ScopeId,
        file: u32,
        position: u32,
        members: &dyn MemberIndex,
        hops: u8,
    ) -> Vec<Target> {
        let facts = &self.files[file as usize].facts;
        let import = &facts.imports[position as usize];
        let sources = self.import_source(scope, file, import, members, hops);
        let Some(item) = import.item else { return sources };
        let item = facts.name(item).to_owned();
        let mut found = Vec::new();
        for source in sources {
            if let Target::Module(id) = source {
                found.extend(self.name_within(id, &item, members, hops + 1));
                if found.is_empty() {
                    // Python: `from package import module`.
                    let package = self.scopes.scopes[id as usize].file;
                    let child = self.scopes.files.child(&self.files[package as usize].path, &item);
                    found.extend(child.map(|file| Target::Module(self.scopes.scope_of(file, ""))));
                }
                if found.is_empty() {
                    // CommonJS: `const { load } = require("./m")`, where `m` exports one object.
                    for export in self.default_export_within(id, members, hops + 1) {
                        found.extend(members.members_named(export, &item).into_iter().map(Target::Symbol));
                    }
                }
            }
        }
        found
    }

    /// What a JavaScript module stands for when it is used as a value itself.
    pub(crate) fn default_export(&mut self, module: ScopeId, members: &dyn MemberIndex) -> Vec<Sym> {
        self.default_export_within(module, members, 0)
    }

    fn default_export_within(&mut self, module: ScopeId, members: &dyn MemberIndex, hops: u8) -> Vec<Sym> {
        let exported = self.name_within(module, "default", members, hops);
        exported
            .into_iter()
            .filter_map(|target| match target {
                Target::Symbol(sym) => Some(sym),
                Target::Module(_) => None,
            })
            .collect()
    }

    /// The module or item that an import's `source` names.
    fn import_source(
        &mut self,
        scope: ScopeId,
        file: u32,
        import: &Import,
        members: &dyn MemberIndex,
        hops: u8,
    ) -> Vec<Target> {
        let source = &self.files[file as usize];
        let written = source.facts.name(import.source);
        if source.family == Family::Rust {
            return self.path_within(scope, &segments(written), members, hops);
        }
        self.scopes
            .files
            .resolve(written, file, &source.path, source.family)
            .map(|target| Target::Module(self.scopes.scope_of(target, "")))
            .into_iter()
            .collect()
    }

    /// Follow a path from a scope, as `a::b::Type::member`.
    pub(crate) fn path(&mut self, scope: ScopeId, path: &[&str], members: &dyn MemberIndex) -> Vec<Target> {
        self.path_within(scope, path, members, 0)
    }

    fn path_within(&mut self, scope: ScopeId, path: &[&str], members: &dyn MemberIndex, hops: u8) -> Vec<Target> {
        let Some((&first, rest)) = path.split_first() else { return Vec::new() };
        let module = &self.scopes.scopes[scope as usize];
        let rust = self.files[module.file as usize].family == Family::Rust;
        let mut current = match first {
            "crate" | "$crate" if rust => vec![Target::Module(module.root)],
            "self" if rust => vec![Target::Module(scope)],
            "super" if rust => module.parent.map(Target::Module).into_iter().collect(),
            _ => {
                let mut found = self.name_within(scope, first, members, hops + 1);
                // A crate name is only meant when something follows it or nothing else matches.
                let reaches_rest = rest.is_empty()
                    || found.iter().any(|target| match target {
                        Target::Module(_) => true,
                        Target::Symbol(sym) => self.is_type(*sym),
                    });
                if !reaches_rest || found.is_empty() {
                    found.extend(self.scopes.crates.get(first).copied().map(Target::Module));
                }
                found
            }
        };
        for &segment in rest {
            let mut next = Vec::new();
            for target in current {
                match target {
                    Target::Module(id) if segment == "super" => {
                        next.extend(self.scopes.scopes[id as usize].parent.map(Target::Module));
                    }
                    Target::Module(id) if segment == "self" => next.push(Target::Module(id)),
                    Target::Module(id) => {
                        let before = next.len();
                        next.extend(self.name_within(id, segment, members, hops + 1));
                        if next.len() == before && !rust {
                            // Python: `package.module.function()` after `import package.module`.
                            let package = self.scopes.scopes[id as usize].file;
                            let child = self.scopes.files.child(&self.files[package as usize].path, segment);
                            next.extend(child.map(|file| Target::Module(self.scopes.scope_of(file, ""))));
                        }
                    }
                    Target::Symbol(owner) => {
                        next.extend(self.member(owner, segment, members, hops));
                    }
                }
            }
            next.dedup();
            current = next;
            if current.is_empty() {
                break;
            }
        }
        current
    }

    fn is_type(&self, sym: Sym) -> bool {
        let file = self.files.partition_point(|file| file.first_symbol <= sym) - 1;
        let file = &self.files[file];
        file.facts.symbols[(sym - file.first_symbol) as usize].kind.is_type()
    }

    /// A member of a type, looking through type aliases.
    fn member(&mut self, owner: Sym, name: &str, members: &dyn MemberIndex, hops: u8) -> Vec<Target> {
        let found = members.members_named(owner, name);
        if !found.is_empty() || hops >= MAX_HOPS {
            return found.into_iter().map(Target::Symbol).collect();
        }
        let Some((target, scope)) = members.alias_target(owner) else { return Vec::new() };
        let bare = target.split('<').next().unwrap_or_default().trim_start_matches(['&', ' ']);
        let mut path = segments(bare);
        path.push(name);
        self.path_within(scope, &path, members, hops + 1)
    }
}
