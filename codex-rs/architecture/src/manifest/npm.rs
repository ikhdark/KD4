//! Owns what a package.json says about its package.

use serde_json::Value;

use super::Manifests;
use super::folder_name;
use crate::package::Dependency;
use crate::package::DependencyKind;
use crate::package::Ecosystem;
use crate::package::Package;
use crate::package::join;
use crate::package::split;
use crate::tree::Tree;

pub(super) const NAME: &str = "package.json";
const TABLES: [(&str, DependencyKind, bool); 4] = [
    ("dependencies", DependencyKind::Normal, false),
    ("optionalDependencies", DependencyKind::Normal, true),
    ("peerDependencies", DependencyKind::Peer, false),
    ("devDependencies", DependencyKind::Development, false),
];
/// How a requirement names a directory instead of a version.
const PATHS: [&str; 3] = ["file:", "link:", "portal:"];
/// A requirement that installs another package under this name.
const ALIAS: &str = "npm:";

pub(super) fn read(tree: &Tree, manifests: &[String], found: &mut Manifests) {
    for path in manifests {
        match tree.text(path).and_then(|text| serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok()) {
            Some(document) => found.packages.push(package(split(path).0, path, &document)),
            None => found.unread.push(path.clone()),
        }
    }
}

fn package(directory: &str, manifest: &str, document: &Value) -> Package {
    let text = |key: &str| document.get(key).and_then(Value::as_str).map(str::to_owned);
    let name = text("name").unwrap_or_else(|| folder_name(directory));
    let mut dependencies = Vec::new();
    for (table, kind, is_optional) in TABLES {
        for (key, requirement) in document.get(table).and_then(Value::as_object).into_iter().flatten() {
            let Some(requirement) = requirement.as_str() else { continue };
            let path = PATHS.iter().find_map(|prefix| requirement.strip_prefix(prefix));
            let alias = requirement.strip_prefix(ALIAS).and_then(|alias| {
                // The name can itself start with an @.
                let at = alias.get(1..)?.find('@').map_or(alias.len(), |at| at + 1);
                Some((alias.get(..at)?, alias.get(at + 1..)))
            });
            let (name, requirement) = match alias {
                Some((name, version)) => (name, version),
                None => (key.as_str(), Some(requirement)),
            };
            dependencies.push(Dependency {
                name: name.to_owned(),
                code_name: key.clone(),
                kind,
                requirement: requirement.map(str::to_owned),
                is_inherited: requirement.is_some_and(|requirement| requirement.starts_with("catalog:")),
                is_optional,
                features: Vec::new(),
                directory: path.map(|path| join(directory, path)),
            });
        }
    }
    let programs = match document.get("bin") {
        Some(Value::String(_)) => vec![split(&name).1.to_owned()],
        Some(Value::Object(programs)) => programs.keys().cloned().collect(),
        _ => Vec::new(),
    };
    Package {
        library: ["main", "module", "exports", "types"].iter().any(|key| document.get(key).is_some()).then(|| name.clone()),
        version: text("version"),
        name,
        directory: directory.to_owned(),
        manifest: manifest.to_owned(),
        ecosystem: Ecosystem::Npm,
        programs,
        dependencies,
        workspace: None,
    }
}
