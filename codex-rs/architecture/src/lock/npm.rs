//! Owns reading package-lock.json.

use std::collections::HashMap;

use serde_json::Map;
use serde_json::Value;

use super::Locked;
use super::Owners;

pub(super) const NAME: &str = "package-lock.json";
const MODULES: &str = "node_modules/";
const TABLES: [&str; 4] = ["dependencies", "optionalDependencies", "peerDependencies", "devDependencies"];

pub(super) fn read(text: &str, owners: &Owners<'_>) -> Option<Vec<Locked>> {
    let document = serde_json::from_str::<Value>(text).ok()?;
    // The first lockfile version has no such table.
    let entries = document.get("packages")?.as_object()?;
    let text = |entry: &Value, key: &str| entry.get(key).and_then(Value::as_str).map(str::to_owned);
    let mut places = HashMap::<&str, usize>::new();
    let mut packages = Vec::new();
    for (path, entry) in entries {
        if entry.get("link").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let installed = path.rfind(MODULES).map(|at| &path[at + MODULES.len()..]);
        let own = installed.is_none().then(|| owners.at(path)).flatten();
        let name = text(entry, "name").or_else(|| installed.map(str::to_owned)).unwrap_or_else(|| path.clone());
        places.insert(path, packages.len());
        packages.push(Locked { name, version: text(entry, "version").unwrap_or_default(), own, dependencies: Vec::new() });
    }
    for (path, entry) in entries {
        let Some(at) = places.get(path.as_str()).copied() else { continue };
        let tables = TABLES.iter().filter(|table| packages[at].own.is_some() || **table != "devDependencies");
        let names = tables.filter_map(|table| entry.get(*table)?.as_object()).flat_map(Map::keys);
        packages[at].dependencies = names.filter_map(|name| installed(path, name, entries, &places)).collect();
    }
    Some(packages)
}

/// Where a package finds a dependency: in its own folder, or in the one of a package around it.
fn installed(path: &str, name: &str, entries: &Map<String, Value>, places: &HashMap<&str, usize>) -> Option<usize> {
    let mut folder = path;
    loop {
        let separator = if folder.is_empty() { "" } else { "/" };
        let candidate = format!("{folder}{separator}{MODULES}{name}");
        if let Some(entry) = entries.get(&candidate) {
            let target = entry.get("resolved").and_then(Value::as_str).filter(|_| !places.contains_key(candidate.as_str()));
            return places.get(target.unwrap_or(&candidate)).copied();
        }
        if folder.is_empty() {
            return None;
        }
        folder = folder.rsplit_once('/').map_or("", |(outer, _)| outer);
    }
}
