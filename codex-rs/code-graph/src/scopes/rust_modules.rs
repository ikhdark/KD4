//! Follows Rust `mod` declarations from each crate root to find the module of every file.

use std::collections::HashMap;
use std::collections::VecDeque;

use super::Entry;
use super::FileModule;
use super::ScopeId;
use super::Scopes;
use crate::facts::SymbolKind;
use crate::graph::Family;
use crate::graph::File;
use crate::packages::Package;

/// Folders beside `src` whose direct files are crates of their own, and whether they only test.
const TARGET_FOLDERS: [(&str, bool); 4] = [("src/bin", false), ("tests", true), ("benches", true), ("examples", false)];

struct Root {
    file: u32,
    identifier: String,
    library: bool,
    test: bool,
}

/// A file with the scope it became and where its child modules are.
struct Opened {
    file: u32,
    scope: ScopeId,
    module: String,
    directory: String,
    test: bool,
}

pub(super) fn link<'f>(scopes: &mut Scopes<'f>, files: &'f [File], packages: &[Package]) -> Vec<FileModule> {
    let by_path: HashMap<&str, u32> =
        files.iter().enumerate().map(|(index, file)| (&*file.path, index as u32)).collect();
    let mut modules: Vec<FileModule> =
        files.iter().map(|_| FileModule { name: String::new(), test: false }).collect();
    let mut pending = VecDeque::new();
    for root in roots(files, packages, &by_path) {
        // Two targets can share a root file; the first one names it.
        if scopes.of_file[root.file as usize].contains_key("") {
            continue;
        }
        let scope = scopes.open(root.file, "", None, None);
        if root.library {
            scopes.crates.entry(root.identifier.clone()).or_insert(scope);
        }
        let path = &files[root.file as usize].path;
        let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory).to_owned();
        pending.push_back(Opened { file: root.file, scope, module: root.identifier, directory, test: root.test });
    }
    while let Some(opened) = pending.pop_front() {
        modules[opened.file as usize] = FileModule { name: opened.module.clone(), test: opened.test };
        open_inline(scopes, files, &opened);
        let facts = &files[opened.file as usize].facts;
        for declaration in &facts.modules {
            let inline = facts.name(declaration.parent);
            let name = facts.name(declaration.name);
            let parent = scopes.scope_of(opened.file, inline);
            let inline_directory = inline.replace("::", "/");
            let directory = join(&opened.directory, &inline_directory);
            let candidates = match declaration.path {
                // Relative to the file's own folder, not to its module folder.
                Some(path) => {
                    let own = &files[opened.file as usize].path;
                    let folder = own.rsplit_once('/').map_or("", |(folder, _)| folder);
                    let folder = if inline.is_empty() { folder } else { directory.as_str() };
                    vec![(normalize(&join(folder, facts.name(path))), None)]
                }
                None => vec![
                    (join(&directory, &format!("{name}.rs")), Some(join(&directory, name))),
                    (join(&directory, &format!("{name}/mod.rs")), Some(join(&directory, name))),
                ],
            };
            let Some((file, directory)) = candidates
                .into_iter()
                .find_map(|(path, directory)| by_path.get(path.as_str()).map(|&file| (file, directory)))
            else {
                continue;
            };
            if let Some(&known) = scopes.of_file[file as usize].get("") {
                scopes.add(parent, name, Entry::Module(known));
                continue;
            }
            let root = scopes.scopes[parent as usize].root;
            let scope = scopes.open(file, "", Some(parent), Some(root));
            scopes.add(parent, name, Entry::Module(scope));
            let separator = if inline.is_empty() { "" } else { "::" };
            // Children of a `#[path]` file sit beside it, like those of a `mod.rs`.
            let directory = directory.unwrap_or_else(|| {
                let path = &files[file as usize].path;
                path.rsplit_once('/').map_or("", |(folder, _)| folder).to_owned()
            });
            pending.push_back(Opened {
                file,
                scope,
                module: format!("{}::{inline}{separator}{name}", opened.module),
                directory,
                test: opened.test || declaration.test,
            });
        }
    }
    // Files that no crate declares still get a scope, so their own names resolve.
    for (index, file) in files.iter().enumerate() {
        if file.family == Family::Rust && !scopes.of_file[index].contains_key("") {
            let scope = scopes.open(index as u32, "", None, None);
            let opened = Opened {
                file: index as u32,
                scope,
                module: file.path.trim_end_matches(".rs").to_owned(),
                directory: String::new(),
                test: false,
            };
            modules[index].name.clone_from(&opened.module);
            open_inline(scopes, files, &opened);
        }
    }
    modules
}

/// Give every inline module of a file its own scope, outermost first.
fn open_inline<'f>(scopes: &mut Scopes<'f>, files: &'f [File], opened: &Opened) {
    let facts = &files[opened.file as usize].facts;
    let root = scopes.scopes[opened.scope as usize].root;
    for symbol in &facts.symbols {
        if symbol.kind != SymbolKind::Module {
            continue;
        }
        let name = facts.name(symbol.name);
        if facts.modules.iter().any(|declared| declared.name == symbol.name && declared.parent == symbol.module) {
            continue;
        }
        let outer = facts.name(symbol.module);
        let parent = scopes.scope_of(opened.file, outer);
        let inline = if outer.is_empty() { name.to_owned() } else { format!("{outer}::{name}") };
        let scope = scopes.open(opened.file, &inline, Some(parent), Some(root));
        scopes.add(parent, name, Entry::Module(scope));
    }
}

fn roots(files: &[File], packages: &[Package], by_path: &HashMap<&str, u32>) -> Vec<Root> {
    let mut roots = Vec::new();
    for package in packages {
        for target in &package.targets {
            if let Some(&file) = by_path.get(target.path.as_str()) {
                roots.push(Root {
                    file,
                    identifier: target.identifier.clone(),
                    library: target.library,
                    test: TARGET_FOLDERS.iter().any(|(folder, test)| {
                        *test && target.path.starts_with(&format!("{}/", join(&package.directory, folder)))
                    }),
                });
            }
        }
        let identifier = package.name.replace('-', "_");
        for (path, suffix) in [("src/main.rs", "main"), ("build.rs", "build")] {
            if let Some(&file) = by_path.get(join(&package.directory, path).as_str()) {
                let identifier = format!("{identifier}[{suffix}]");
                roots.push(Root { file, identifier, library: false, test: false });
            }
        }
    }
    let folders: HashMap<String, (&Package, bool)> = packages
        .iter()
        .filter(|package| !package.targets.is_empty())
        .flat_map(|package| {
            TARGET_FOLDERS.iter().map(move |(folder, test)| (join(&package.directory, folder), (package, *test)))
        })
        .collect();
    for (index, file) in files.iter().enumerate() {
        if file.family != Family::Rust {
            continue;
        }
        let Some((directory, name)) = file.path.rsplit_once('/') else { continue };
        // `tests/suite/main.rs` is a target too.
        let (folder, name) = if name == "main.rs" {
            directory.rsplit_once('/').unwrap_or(("", directory))
        } else {
            (directory, name.trim_end_matches(".rs"))
        };
        if let Some((package, test)) = folders.get(folder) {
            roots.push(Root {
                file: index as u32,
                identifier: format!("{}[{name}]", package.name.replace('-', "_")),
                library: false,
                test: *test,
            });
        }
    }
    roots
}

fn join(directory: &str, path: &str) -> String {
    match (directory.is_empty(), path.is_empty()) {
        (true, _) => path.to_owned(),
        (false, true) => directory.to_owned(),
        (false, false) => format!("{directory}/{path}"),
    }
}

/// Resolve `.` and `..` by text.
pub(super) fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}
