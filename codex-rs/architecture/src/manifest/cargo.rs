//! Owns what a Cargo.toml says about its package, with what the workspace adds to it.

use std::collections::BTreeMap;

use toml::Table;
use toml::Value;

use super::Manifests;
use super::nearest;
use crate::package::Dependency;
use crate::package::DependencyKind;
use crate::package::Ecosystem;
use crate::package::Package;
use crate::package::Patch;
use crate::package::is_within;
use crate::package::join;
use crate::package::split;
use crate::tree::Tree;

pub(super) const NAME: &str = "Cargo.toml";
const WORKSPACE: &str = "workspace";
const TABLES: [(&str, DependencyKind); 3] = [
    ("dependencies", DependencyKind::Normal),
    ("build-dependencies", DependencyKind::Build),
    ("dev-dependencies", DependencyKind::Development),
];

/// The manifests by their directory.
type Documents = BTreeMap<String, Table>;

pub(super) fn read(tree: &Tree, manifests: &[String], found: &mut Manifests) {
    let mut documents = Documents::new();
    let mut open = manifests.to_vec();
    while let Some(path) = open.pop() {
        let directory = split(&path).0;
        if documents.contains_key(directory) {
            continue;
        }
        let Some(document) = tree.text(&path).and_then(|text| text.parse::<Table>().ok()) else {
            // A path that a manifest names can be wrong, or lie outside of a commit.
            found.unread.extend(tree.holds(&path).then_some(path));
            continue;
        };
        // A package that Git does not know yet is found through those that build on it.
        open.extend(named_paths(&document).map(|path| join(&join(directory, path), NAME)).filter(|path| !path.starts_with("..")));
        documents.insert(directory.to_owned(), document);
    }
    for (directory, document) in &documents {
        let Some(workspace) = table(document, WORKSPACE) else { continue };
        let offers = table(workspace, "dependencies").into_iter().flatten();
        found.offers.insert(directory.clone(), offers.map(|(name, value)| (name.clone(), requirement(value))).collect());
    }
    let mut own = BTreeMap::new();
    for (directory, document) in &documents {
        let sources = table(document, "patch").into_iter().flatten().filter_map(|(_, source)| source.as_table());
        for (name, patch) in sources.flatten() {
            let text = |key| patch.get(key).and_then(Value::as_str);
            let name = text("package").unwrap_or(name).to_owned();
            let (path, git) = (text("path").map(|path| join(directory, path)), text("git").map(str::to_owned));
            // A workspace can also have others use its own package instead of the published one.
            match path {
                Some(path) if path == *directory || lists(document, directory, &path) => { own.insert(name, path); }
                path if !found.patches.iter().any(|known| known.name == name) => found.patches.push(Patch { name, directory: path, git }),
                _ => {}
            }
        }
    }
    let is_patch = |directory: &str| found.patches.iter().any(|patch| patch.directory.as_deref() == Some(directory));
    let packages = documents.iter().filter(|(directory, _)| !is_patch(directory));
    let packages = packages.filter_map(|(directory, document)| package(tree, directory, document, &documents));
    let mut packages = packages.collect::<Vec<_>>();
    for dependency in packages.iter_mut().flat_map(|package| &mut package.dependencies).filter(|dependency| dependency.directory.is_none()) {
        dependency.directory = own.get(&dependency.name).cloned();
    }
    found.packages.extend(packages);
}

/// The paths that a manifest gives for its dependencies, as a package or as a workspace.
fn named_paths(document: &Table) -> impl Iterator<Item = &str> {
    let platforms = table(document, "target").into_iter().flatten().filter_map(|(_, platform)| platform.as_table());
    let parts = std::iter::once(document).chain(table(document, WORKSPACE)).chain(platforms);
    let tables = parts.flat_map(|part| TABLES.into_iter().filter_map(|(key, _)| table(part, key)));
    tables.flatten().filter_map(|(_, value)| value.get("path")?.as_str())
}

/// Whether the workspace in `root` names this directory as a member.
fn lists(document: &Table, root: &str, directory: &str) -> bool {
    let options = glob::MatchOptions { require_literal_separator: true, ..Default::default() };
    strings(document, "members").any(|member| {
        let member = join(root, member);
        member == directory || glob::Pattern::new(&member).is_ok_and(|pattern| pattern.matches_with(directory, options))
    })
}

/// Whether the workspace in `root` leaves this directory out.
fn excludes(document: &Table, root: &str, directory: &str) -> bool {
    strings(document, "exclude").any(|excluded| is_within(directory, &join(root, excluded))) && !lists(document, root, directory)
}

fn strings<'a>(document: &'a Table, key: &str) -> impl Iterator<Item = &'a str> {
    let list = table(document, WORKSPACE).and_then(|workspace| workspace.get(key)?.as_array());
    list.into_iter().flatten().filter_map(Value::as_str)
}
fn table<'a>(table: &'a Table, key: &str) -> Option<&'a Table> {
    table.get(key)?.as_table()
}

fn requirement(value: &Value) -> Option<String> {
    value.as_str().or_else(|| value.get("version")?.as_str()).map(str::to_owned)
}

fn package(tree: &Tree, directory: &str, document: &Table, documents: &Documents) -> Option<Package> {
    let package = table(document, "package")?;
    let name = package.get("name")?.as_str()?.to_owned();
    let workspace = match package.get("workspace").and_then(Value::as_str) {
        Some(path) => Some(join(directory, path)),
        None => nearest(directory, |folder| {
            documents.get(folder).is_some_and(|document| document.contains_key(WORKSPACE) && !excludes(document, folder, directory))
        }),
    };
    let shared = workspace.as_deref().and_then(|folder| table(documents.get(folder)?, WORKSPACE));
    let offers = shared.and_then(|shared| table(shared, "dependencies"));
    let version = match package.get("version") {
        Some(Value::String(version)) => Some(version.clone()),
        Some(_) => shared.and_then(|shared| table(shared, "package")?.get("version")?.as_str()).map(str::to_owned),
        None => None,
    };

    let mut dependencies = Vec::new();
    let platforms = table(document, "target").into_iter().flatten().filter_map(|(_, platform)| platform.as_table());
    for part in std::iter::once(document).chain(platforms) {
        for (key, kind) in TABLES {
            for (name, value) in table(part, key).into_iter().flatten() {
                let is_inherited = value.get("workspace").and_then(Value::as_bool) == Some(true);
                let (origin, base) = match is_inherited.then(|| offers?.get(name)).flatten() {
                    Some(offer) => (offer, workspace.as_deref().unwrap_or_default()),
                    None => (value, directory),
                };
                let renamed = origin.get("package").and_then(Value::as_str);
                let features = [origin, value].into_iter().filter_map(|value| value.get("features")?.as_array()).flatten();
                let mut features = features.filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>();
                features.sort_unstable();
                features.dedup();
                dependencies.push(Dependency {
                    name: renamed.unwrap_or(name).to_owned(),
                    code_name: Ecosystem::Cargo.code_name(name),
                    kind,
                    requirement: requirement(origin),
                    is_inherited,
                    is_optional: value.get("optional").and_then(Value::as_bool) == Some(true),
                    features,
                    directory: origin.get("path").and_then(Value::as_str).map(|path| join(base, path)),
                });
            }
        }
    }

    let at = |path: &str| join(directory, path);
    let bins = || document.get("bin").and_then(Value::as_array).into_iter().flatten();
    let mut programs = bins().filter_map(|bin| bin.get("name")?.as_str()).map(str::to_owned).collect::<Vec<_>>();
    // A `[[bin]]` can give a file another name than the one it has by its place.
    let is_named = |path: &str| bins().filter_map(|bin| bin.get("path")?.as_str()).any(|named| join("", named) == path);
    if tree.holds(&at("src/main.rs")) && !is_named("src/main.rs") {
        programs.push(name.clone());
    }
    for path in tree.within(&at("src/bin")) {
        let Some(path) = path.strip_prefix(directory).map(|path| path.trim_start_matches('/')) else { continue };
        let program = path.strip_prefix("src/bin/").and_then(|rest| rest.strip_suffix("/main.rs").or_else(|| rest.strip_suffix(".rs")));
        programs.extend(program.filter(|name| !name.contains('/') && !is_named(path)).map(str::to_owned));
    }
    programs.sort_unstable();
    programs.dedup();
    let library = table(document, "lib");
    let has_library = library.is_some() || tree.holds(&at("src/lib.rs"));
    let library = library.and_then(|library| library.get("name")?.as_str()).map_or_else(|| Ecosystem::Cargo.code_name(&name), str::to_owned);
    Some(Package {
        library: has_library.then_some(library),
        name,
        directory: directory.to_owned(),
        manifest: at(NAME),
        ecosystem: Ecosystem::Cargo,
        version,
        programs,
        dependencies,
        workspace,
    })
}
