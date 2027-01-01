//! Owns the module tree of every crate in a workspace, and the files that hold it.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use crate::cache;
use crate::facts::FILE_SCOPE;
use crate::facts::Facts;
use crate::facts::Name;
use crate::facts::Presence;
use crate::facts::Visibility;
use crate::manifest::Workspace;
use crate::manifest::lexical;

pub(crate) type ModuleId = u32;
pub(crate) type FileId = u32;

const MAX_MODULES: usize = 60_000;
const PUBLIC: Presence = Presence { visibility: Visibility::Public, is_certain: true };

pub(crate) struct File {
    pub(crate) path: PathBuf,
    pub(crate) facts: Arc<Facts>,
}

pub(crate) struct Crate {
    /// The index of its package in the workspace.
    pub(crate) package: u32,
    pub(crate) root: ModuleId,
    pub(crate) is_library: bool,
    pub(crate) is_macro: bool,
    /// Cargo compiles its test code.
    pub(crate) has_tests: bool,
}

pub(crate) struct Module {
    pub(crate) owner: u32,
    pub(crate) parent: Option<ModuleId>,
    pub(crate) name: Name,
    pub(crate) file: FileId,
    /// Its scope in the file.
    pub(crate) scope: u32,
    pub(crate) children: HashMap<Name, Vec<ModuleId>>,
    /// Every build that reads the crate compiles it. False also where names have the meaning of edition 2015.
    pub(crate) is_certain: bool,
    /// How its parent declares it.
    pub(crate) presence: Presence,
    /// A child of it is declared without a file that could be found.
    pub(crate) missing: Vec<(Name, u32)>,
    /// Where its children look for their files.
    folder: PathBuf,
}

#[derive(Default)]
pub(crate) struct Modules {
    pub(crate) files: Vec<File>,
    pub(crate) crates: Vec<Crate>,
    pub(crate) modules: Vec<Module>,
    /// Every module was followed.
    pub(crate) is_complete: bool,
}

/// A module whose file is not read yet, with the paths that it can be at and where its children then are.
struct Open {
    owner: u32,
    parent: Option<ModuleId>,
    name: Name,
    line: u32,
    is_certain: bool,
    presence: Presence,
    candidates: Vec<(PathBuf, PathBuf)>,
}

impl Modules {
    pub(crate) fn read(workspace: &Workspace, deadline: Instant) -> Self {
        let mut tree = Self { is_complete: true, ..Self::default() };
        let mut open = Vec::new();
        for (package, target) in workspace.packages.iter().enumerate().flat_map(|(at, package)| package.targets.iter().map(move |target| (at, target))) {
            let owner = tree.crates.len() as u32;
            tree.crates.push(Crate { package: package as u32, root: 0, is_library: target.is_library, is_macro: target.is_macro, has_tests: target.has_tests });
            let folder = target.root.parent().unwrap_or(&workspace.root).to_path_buf();
            open.push(Open {
                owner, parent: None, name: "crate".into(), line: 0, is_certain: target.is_certain, presence: PUBLIC, candidates: vec![(target.root.clone(), folder)],
            });
        }
        let mut known = HashMap::new();
        while !open.is_empty() {
            // The usual place comes first, so a second look is rare.
            let mut found = Vec::with_capacity(open.len());
            found.resize_with(open.len(), || None);
            for choice in 0..2 {
                let wanted = open.iter().enumerate().filter(|(at, _)| found[*at].is_none())
                    .filter_map(|(at, open)| Some((at, open.candidates.get(choice)?.0.clone()))).collect::<Vec<_>>();
                let paths = wanted.iter().map(|(_, path)| path.clone()).collect::<Vec<_>>();
                let (facts, is_complete) = cache::facts(&paths, deadline);
                tree.is_complete &= is_complete;
                for ((at, path), facts) in wanted.into_iter().zip(facts) {
                    found[at] = facts.map(|facts| (choice, path, facts));
                }
            }
            if !tree.is_complete || tree.modules.len() + open.len() > MAX_MODULES {
                tree.is_complete = false;
                return tree;
            }
            let mut next = Vec::new();
            for (entry, found) in open.into_iter().zip(found) {
                let Some((choice, path, facts)) = found else {
                    if entry.is_certain && let Some(parent) = entry.parent {
                        tree.modules[parent as usize].missing.push((entry.name, entry.line));
                    }
                    continue;
                };
                let file = *known.entry(path.clone()).or_insert_with(|| {
                    tree.files.push(File { path, facts: Arc::clone(&facts) });
                    tree.files.len() as FileId - 1
                });
                let folder = entry.candidates.into_iter().nth(choice).map(|(_, folder)| folder).unwrap_or_default();
                let (owner, parent, is_certain, presence) = (entry.owner, entry.parent, entry.is_certain, entry.presence);
                if tree.is_inside(parent, file) {
                    // Only a condition that never holds can make a file a module of itself.
                    continue;
                }
                let module = Module {
                    owner, parent, name: entry.name, file, scope: FILE_SCOPE, children: HashMap::new(), is_certain, presence,
                    missing: Vec::new(), folder,
                };
                let id = tree.add(module);
                if parent.is_none() {
                    tree.crates[owner as usize].root = id;
                }
                tree.descend(id, &facts, &mut next);
            }
            open = next;
        }
        tree
    }

    fn is_inside(&self, parent: Option<ModuleId>, file: FileId) -> bool {
        let mut around = parent;
        while let Some(id) = around {
            let module = self.module(id);
            if module.file == file {
                return true;
            }
            around = module.parent;
        }
        false
    }

    fn add(&mut self, module: Module) -> ModuleId {
        let id = self.modules.len() as ModuleId;
        if let Some(parent) = module.parent {
            self.modules[parent as usize].children.entry(module.name.clone()).or_default().push(id);
        }
        self.modules.push(module);
        id
    }

    /// Add the modules whose bodies are in this file, and ask for the files of the others.
    fn descend(&mut self, id: ModuleId, facts: &Facts, next: &mut Vec<Open>) {
        let module = &self.modules[id as usize];
        let (owner, file, folder, is_certain) = (module.owner, module.file, module.folder.clone(), module.is_certain);
        for declaration in &facts.scope(module.scope).modules {
            let name = declaration.name.clone();
            let presence = declaration.presence;
            let is_compiled = !declaration.is_test || self.crates[owner as usize].has_tests;
            let is_certain = is_certain && presence.is_certain && is_compiled;
            if let Some(scope) = declaration.body {
                // An attribute moves the folder of the modules inside, by rules that differ between kinds of files.
                let is_certain = is_certain && declaration.file.is_none();
                let folder = folder.join(&*name);
                let module = Module {
                    owner, parent: Some(id), name, file, scope, children: HashMap::new(), is_certain, presence,
                    missing: Vec::new(), folder,
                };
                let child = self.add(module);
                self.descend(child, facts, next);
                continue;
            }
            let candidates = match &declaration.file {
                Some(given) => {
                    // Such a path starts at the folder of the file, or of the module around it.
                    let module = &self.modules[id as usize];
                    let source = self.files[file as usize].path.parent().unwrap_or(Path::new(""));
                    let path = lexical(&if module.scope == FILE_SCOPE { source } else { &folder }.join(&**given));
                    let folder = path.parent().unwrap_or(Path::new("")).to_path_buf();
                    vec![(path, folder)]
                }
                None => {
                    let own = folder.join(&*name);
                    vec![(folder.join(format!("{name}.rs")), own.clone()), (own.join("mod.rs"), own)]
                }
            };
            next.push(Open { owner, parent: Some(id), name, line: declaration.line, is_certain, presence, candidates });
        }
    }

    pub(crate) fn module(&self, id: ModuleId) -> &Module {
        &self.modules[id as usize]
    }

    pub(crate) fn facts(&self, id: ModuleId) -> &Facts {
        &self.files[self.module(id).file as usize].facts
    }

    /// The path of a module as code in another crate would write it.
    pub(crate) fn path(&self, workspace: &Workspace, id: ModuleId) -> String {
        let mut names = Vec::new();
        let mut at = Some(id);
        while let Some(id) = at {
            let module = self.module(id);
            at = module.parent;
            if at.is_some() {
                names.push(module.name.to_string());
            }
        }
        let owner = &self.crates[self.module(id).owner as usize];
        let package = &workspace.packages[owner.package as usize];
        let library = package.library().filter(|_| owner.is_library).map(|library| library.name.clone());
        names.push(library.unwrap_or_else(|| "crate".into()));
        names.reverse();
        names.join("::")
    }
}
