//! Owns reading pnpm-lock.yaml, in the one form that pnpm writes it. This is not a YAML parser.

use std::collections::BTreeSet;
use std::collections::HashMap;

use super::Locked;
use super::Owners;

pub(super) const NAME: &str = "pnpm-lock.yaml";
const VERSION: &str = "lockfileVersion: '9.0'";
const IMPORTERS: &str = "importers";
const SNAPSHOTS: &str = "snapshots";

/// One line as its indentation, its key and its value.
fn field(line: &str) -> Option<(usize, &str, &str)> {
    let text = line.trim_start_matches(' ');
    let (key, value) = match text.strip_prefix('\'') {
        // A name cannot hold a quote.
        Some(quoted) => quoted.split_once("':")?,
        None => text.split_once(": ").or_else(|| Some((text.strip_suffix(':')?, "")))?,
    };
    Some((line.len() - text.len(), key, value.trim().trim_matches('\'')))
}

/// A name with its version, without the peers that this installation of it got.
fn without_peers(name: &str) -> &str {
    name.split('(').next().unwrap_or(name)
}

/// The entry that a dependency means. Another package under this name is given in full.
fn target(name: &str, version: &str) -> String {
    let version = without_peers(version);
    if version.get(1..).is_some_and(|rest| rest.contains('@')) { version.to_owned() } else { format!("{name}@{version}") }
}

pub(super) fn read(text: &str, owners: &Owners<'_>) -> Option<Vec<Locked>> {
    let mut lines = text.lines();
    if lines.next()?.trim_end() != VERSION {
        return None;
    }
    let (mut section, mut table, mut dependency) = ("", "", "");
    let mut packages = Vec::<Locked>::new();
    let mut places = HashMap::<&str, usize>::new();
    // What each entry names, to be looked up when all are known.
    let mut named = Vec::<BTreeSet<String>>::new();
    // The entry that the lines belong to.
    let mut at = 0;
    // No list holds a dependency.
    for line in lines.filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with("- ")) {
        let (indent, key, value) = match field(line) {
            Some(field) => field,
            None if section != IMPORTERS && section != SNAPSHOTS => continue,
            None => return None,
        };
        if indent == 0 {
            section = key;
            continue;
        }
        let is_importer = section == IMPORTERS;
        if !is_importer && section != SNAPSHOTS {
            continue;
        }
        match indent {
            2 => {
                let own = is_importer.then(|| owners.at(key)).flatten();
                // Installations that differ only in their peers are one package here.
                let id = without_peers(key);
                let (name, version) = match own {
                    Some(own) => (owners.packages[own].name.as_str(), ""),
                    None if is_importer => (key, ""),
                    None => id.rsplit_once('@')?,
                };
                at = match places.get(id).filter(|_| !is_importer) {
                    Some(known) => *known,
                    None => {
                        packages.push(Locked { name: name.into(), version: version.into(), own, dependencies: Vec::new() });
                        named.push(BTreeSet::new());
                        packages.len() - 1
                    }
                };
                if !is_importer {
                    places.insert(id, at);
                }
            }
            4 => table = key,
            _ if table != "dependencies" && table != "optionalDependencies" && !(is_importer && table == "devDependencies") => {}
            6 if is_importer => dependency = key,
            6 => { named.get_mut(at)?.insert(target(key, value)); }
            8 if is_importer && key == "version" => { named.get_mut(at)?.insert(target(dependency, value)); }
            _ => {}
        }
    }
    for (locked, names) in packages.iter_mut().zip(named) {
        locked.dependencies = names.iter().filter_map(|name| places.get(name.as_str()).copied()).collect();
    }
    Some(packages)
}
