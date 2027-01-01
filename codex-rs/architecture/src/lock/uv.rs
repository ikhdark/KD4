//! Owns reading uv.lock.

use toml::Table;
use toml::Value;

use super::Locked;
use super::Owners;

pub(super) const NAME: &str = "uv.lock";
/// How the source of an entry names a folder of this repository.
const FOLDERS: [&str; 4] = ["editable", "virtual", "directory", "path"];
const GROUPS: [&str; 2] = ["optional-dependencies", "dev-dependencies"];

pub(super) fn read(text: &str, owners: &Owners<'_>) -> Option<Vec<Locked>> {
    let document = text.parse::<Table>().ok()?;
    let entries = document.get("package").and_then(Value::as_array)?;
    let field = |entry: &Value, key: &str| entry.get(key).and_then(Value::as_str).map(str::to_owned);
    let mut packages = Vec::new();
    for entry in entries {
        let folder = entry.get("source").and_then(|source| FOLDERS.iter().find_map(|key| source.get(key)?.as_str()));
        packages.push(Locked {
            name: field(entry, "name")?,
            version: field(entry, "version").unwrap_or_default(),
            own: folder.and_then(|folder| owners.at(folder)),
            dependencies: Vec::new(),
        });
    }
    for (at, entry) in entries.iter().enumerate() {
        let groups = GROUPS.iter().filter_map(|key| entry.get(key)?.as_table()).flat_map(|group| group.values());
        let named = entry.get("dependencies").into_iter().chain(groups).filter_map(Value::as_array).flatten();
        let places = named.filter_map(|dependency| {
            // The version is given only where the lock holds several.
            let (name, version) = (field(dependency, "name")?, field(dependency, "version"));
            packages.iter().position(|locked| locked.name == name && version.as_ref().is_none_or(|version| *version == locked.version))
        });
        let places = places.collect();
        packages[at].dependencies = places;
    }
    Some(packages)
}
