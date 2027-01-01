//! Owns which packages a build can need, from the lockfile that Cargo resolved.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;

use toml::Table;
use toml::Value;

use crate::cargo_launch::read_table;
use crate::cargo_launch::workspace_root;

const DEPENDENCY_TABLES: [&str; 3] = ["dependencies", "build-dependencies", "dev-dependencies"];

/// Every package below the selected ones. `None` without a lockfile to read them from: a build
/// whose dependencies were never resolved is either small or about to resolve them.
pub(crate) fn needed(
    root: &Path,
    manifest: &Path,
    package: &Table,
    selected: &[String],
) -> Option<HashSet<String>> {
    let direct = direct_dependencies(package);
    let own = read_table(&root.join("Cargo.lock"));
    // A new crate has no lockfile yet. The checkout that it takes its crates from has one.
    let lock = own.or_else(|| {
        direct.iter().filter_map(|(_, path)| path.as_deref()).find_map(|path| {
            let manifest = std::path::absolute(manifest.parent()?.join(path).join("Cargo.toml")).ok()?;
            let (root, _) = workspace_root(&manifest, &read_table(&manifest)?)?;
            read_table(&root.join("Cargo.lock"))
        })
    })?;
    let mut graph: HashMap<&str, Vec<&str>> = HashMap::new();
    for entry in lock.get("package")?.as_array()? {
        let Some(name) = entry.get("name").and_then(Value::as_str) else { continue };
        let below = entry.get("dependencies").and_then(Value::as_array).into_iter().flatten()
            .filter_map(Value::as_str)
            // An entry can carry a version and source after its name.
            .filter_map(|dependency| dependency.split(' ').next());
        graph.entry(name).or_default().extend(below);
    }
    let named = package.get("package").and_then(|table| table.get("name")).and_then(Value::as_str);
    let mut pending: Vec<&str> = if !selected.is_empty() {
        selected.iter().map(|spec| package_name(spec)).collect()
    } else if let Some(name) = named {
        std::iter::once(name).chain(direct.iter().map(|(name, _)| name.as_str())).collect()
    } else {
        graph.keys().copied().collect()
    };
    let mut needed = HashSet::new();
    while let Some(name) = pending.pop() {
        if needed.insert(name.to_owned()) {
            pending.extend(graph.get(name).into_iter().flatten());
        }
    }
    Some(needed)
}

/// `name`, `name@version` or a URL that ends in `#name@version`.
fn package_name(spec: &str) -> &str {
    let spec = spec.rsplit_once('#').map_or(spec, |(_, name)| name);
    spec.split_once('@').map_or(spec, |(name, _)| name)
}

/// The packages that the manifest names, with the folder of those taken from disk.
fn direct_dependencies(manifest: &Table) -> Vec<(String, Option<String>)> {
    let platforms = manifest.get("target").and_then(Value::as_table).into_iter().flatten()
        .filter_map(|(_, table)| table.as_table());
    std::iter::once(manifest).chain(platforms)
        .flat_map(|table| DEPENDENCY_TABLES.iter().filter_map(|kind| table.get(*kind)?.as_table()))
        .flatten()
        .map(|(key, value)| {
            let text = |name: &str| value.get(name).and_then(Value::as_str).map(str::to_owned);
            (text("package").unwrap_or_else(|| key.clone()), text("path"))
        })
        .collect()
}
