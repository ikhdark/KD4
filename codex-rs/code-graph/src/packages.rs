//! Reads which packages a source tree holds and how they depend on each other.

use std::collections::BTreeSet;
use std::collections::HashMap;

/// A Cargo or npm package. Paths use `/` and are relative to the indexed root.
#[derive(Clone, Debug)]
pub struct Package {
    pub name: String,
    /// Directory of the manifest; empty for the root.
    pub directory: String,
    pub kind: PackageKind,
    /// Names of the packages it depends on, limited to packages of this tree.
    pub dependencies: BTreeSet<String>,
    /// Explicit source roots of Cargo targets: path and the name other crates use for it.
    pub(crate) targets: Vec<Target>,
    /// Module that an npm package name resolves to.
    pub(crate) main: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageKind {
    Cargo,
    Npm,
}

#[derive(Clone, Debug)]
pub(crate) struct Target {
    pub(crate) path: String,
    pub(crate) library: bool,
    /// The identifier that `use` paths start with.
    pub(crate) identifier: String,
}

pub(crate) const MANIFESTS: [&str; 2] = ["Cargo.toml", "package.json"];

/// `manifests` holds (relative path, text) of every manifest in the tree.
pub(crate) fn read(manifests: &[(String, String)]) -> Vec<Package> {
    let mut packages = Vec::new();
    for (path, text) in manifests {
        let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
        let package = if path.ends_with("Cargo.toml") {
            cargo_package(directory, text)
        } else {
            npm_package(directory, text)
        };
        packages.extend(package);
    }
    packages.sort_by(|a, b| a.directory.cmp(&b.directory));
    // External dependencies are not part of the tree and answer no question about it.
    let known: BTreeSet<String> = packages.iter().map(|package| package.name.clone()).collect();
    for package in &mut packages {
        package.dependencies.retain(|name| known.contains(name));
    }
    packages
}

fn join(directory: &str, path: &str) -> String {
    let path = path.replace('\\', "/");
    let path = path.trim_start_matches("./");
    if directory.is_empty() { path.to_owned() } else { format!("{directory}/{path}") }
}

fn cargo_package(directory: &str, text: &str) -> Option<Package> {
    let manifest: toml::Table = text.parse().ok()?;
    let name = manifest.get("package")?.get("name")?.as_str()?.to_owned();
    let mut dependencies = BTreeSet::new();
    let mut tables = vec![&manifest];
    if let Some(platforms) = manifest.get("target").and_then(toml::Value::as_table) {
        tables.extend(platforms.values().filter_map(toml::Value::as_table));
    }
    for table in tables {
        for kind in ["dependencies", "dev-dependencies", "build-dependencies"] {
            for (key, value) in table.get(kind).and_then(toml::Value::as_table).into_iter().flatten() {
                let renamed = value.get("package").and_then(toml::Value::as_str);
                dependencies.insert(renamed.unwrap_or(key).to_owned());
            }
        }
    }
    let text_of = |value: Option<&toml::Value>, key: &str| {
        value.and_then(|value| value.get(key)).and_then(toml::Value::as_str).map(str::to_owned)
    };
    let library = manifest.get("lib");
    let mut targets = vec![Target {
        path: join(directory, text_of(library, "path").as_deref().unwrap_or("src/lib.rs")),
        library: true,
        identifier: text_of(library, "name").unwrap_or_else(|| name.clone()).replace('-', "_"),
    }];
    for kind in ["bin", "test", "example", "bench"] {
        for target in manifest.get(kind).and_then(toml::Value::as_array).into_iter().flatten() {
            if let Some(path) = text_of(Some(target), "path") {
                targets.push(Target {
                    path: join(directory, &path),
                    library: false,
                    identifier: text_of(Some(target), "name").unwrap_or_default(),
                });
            }
        }
    }
    Some(Package { name, directory: directory.to_owned(), kind: PackageKind::Cargo, dependencies, targets, main: None })
}

fn npm_package(directory: &str, text: &str) -> Option<Package> {
    let manifest: serde_json::Value = serde_json::from_str(text).ok()?;
    let name = manifest["name"].as_str()?.to_owned();
    let mut dependencies = BTreeSet::new();
    for kind in ["dependencies", "devDependencies", "peerDependencies"] {
        dependencies.extend(manifest[kind].as_object().into_iter().flat_map(|entries| entries.keys().cloned()));
    }
    let main = ["source", "module", "main"].into_iter().find_map(|key| manifest[key].as_str());
    Some(Package {
        name,
        directory: directory.to_owned(),
        kind: PackageKind::Npm,
        dependencies,
        targets: Vec::new(),
        main: main.map(|main| join(directory, main)),
    })
}

/// The package whose directory holds the file most closely.
pub(crate) fn owner_of(packages: &[Package], by_directory: &HashMap<&str, u32>, file: &str) -> Option<u32> {
    if packages.is_empty() {
        return None;
    }
    let mut directory = file;
    while let Some((parent, _)) = directory.rsplit_once('/') {
        if let Some(&index) = by_directory.get(parent) {
            return Some(index);
        }
        directory = parent;
    }
    by_directory.get("").copied()
}
