//! Owns reading Cargo.lock.

use std::collections::HashMap;

use toml::Table;
use toml::Value;

use super::Locked;
use super::Owners;

pub(super) const NAME: &str = "Cargo.lock";

pub(super) fn read(text: &str, owners: &Owners<'_>) -> Option<Vec<Locked>> {
    let document = text.parse::<Table>().ok()?;
    let entries = document.get("package").and_then(Value::as_array)?;
    let field = |entry: &Value, key: &str| entry.get(key).and_then(Value::as_str).map(str::to_owned);
    // A dependency is given by name alone, or with version and source as far as the name is not enough.
    let mut places = HashMap::<String, usize>::new();
    let mut packages = Vec::new();
    for entry in entries {
        let (name, version, source) = (field(entry, "name")?, field(entry, "version")?, field(entry, "source"));
        places.entry(name.clone()).or_insert(packages.len());
        places.entry(format!("{name} {version}")).or_insert(packages.len());
        if let Some(source) = &source {
            places.insert(format!("{name} {version} ({source})"), packages.len());
        }
        // Without a source it lies in the repository: a package of its own, or a copy of a published one.
        let own = source.is_none().then(|| owners.named(&name)).flatten();
        packages.push(Locked { name, version, own, dependencies: Vec::new() });
    }
    for (at, entry) in entries.iter().enumerate() {
        let dependencies = entry.get("dependencies").and_then(Value::as_array).into_iter().flatten();
        packages[at].dependencies = dependencies.filter_map(|name| places.get(name.as_str()?).copied()).collect();
    }
    Some(packages)
}
