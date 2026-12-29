//! Owns which folders the code of a JavaScript package comes from: its own and those of the packages
//! that the workspace links into it, and what a build left there.

use codex_shell_command::launch::is_built;
use serde_json::Value;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use super::launch::BuiltPart;
use super::launch::newest;
use super::names::file_key;
use super::names::keys;

const MANIFEST: &str = "package.json";
const MAX_PACKAGES: usize = 64;
/// Where bundlers and compilers leave the code of a package.
const OUTPUTS: &[&str] = &["dist", "build", "out", "lib", ".next", ".output"];
/// Which file a package stands for, by the one who asks. Bundlers look for a module first.
const CONDITIONS: &[&str] = &["import", "module", "node", "default", "require", "browser"];

pub(super) fn is_installed(file: &Path) -> bool {
    file.components().any(|part| part.as_os_str() == "node_modules")
}

/// The nearest folder above that has a manifest.
pub(super) fn home(folder: &Path) -> Option<PathBuf> {
    folder.ancestors().find(|folder| folder.join(MANIFEST).is_file()).map(Path::to_path_buf)
}

/// The name of a package in front of the path inside of it.
fn package_name(name: &str) -> &str {
    let depth = if name.starts_with('@') { 2 } else { 1 };
    let end = name.match_indices('/').nth(depth - 1).map_or(name.len(), |(at, _)| at);
    &name[..end]
}

/// The folder of a package that is only linked into `node_modules`, so it belongs to the project.
pub(super) fn linked(name: &str, folder: &Path) -> Option<PathBuf> {
    let mut places = folder.ancestors().map(|folder| folder.join("node_modules").join(package_name(name)));
    let link = places.find(|path| path.symlink_metadata().is_ok())?;
    let is_link = !link.symlink_metadata().is_ok_and(|metadata| metadata.is_dir());
    // pnpm links packages from outside the project as well.
    is_link.then(|| link.canonicalize().ok()).flatten().filter(|target| !is_installed(target))
}

fn manifest(package: &Path) -> Value {
    let text = std::fs::read_to_string(package.join(MANIFEST)).unwrap_or_default();
    serde_json::from_str(&text).unwrap_or_default()
}

/// The file that a module name means in the package that it names.
pub(super) fn entry(name: &str, package: &Path) -> Option<PathBuf> {
    let manifest = manifest(package);
    let inside = name[package_name(name).len()..].trim_start_matches('/');
    let exports = &manifest["exports"];
    let chosen = match exports.as_object() {
        // Without paths the object holds only conditions.
        Some(paths) if paths.keys().any(|path| path.starts_with('.')) => {
            let path = if inside.is_empty() { ".".to_owned() } else { format!("./{inside}") };
            condition(&exports[path.as_str()])
        }
        _ if inside.is_empty() => condition(exports).or_else(|| manifest["module"].as_str()).or_else(|| manifest["main"].as_str()),
        _ => None,
    };
    let chosen = chosen.unwrap_or(if inside.is_empty() { "index.js" } else { inside });
    std::path::absolute(package.join(chosen)).ok()
}

fn condition(value: &Value) -> Option<&str> {
    match value {
        Value::String(path) => Some(path),
        Value::Object(choices) => CONDITIONS.iter().find_map(|name| condition(choices.get(*name)?)),
        _ => None,
    }
}

/// The package around the folder with all that it is linked to. Without a manifest only the folder.
pub(super) fn workspace(folder: &Path) -> BTreeSet<PathBuf> {
    let Some(home) = home(folder) else { return BTreeSet::from([folder.to_path_buf()]) };
    let mut packages = BTreeSet::new();
    let mut open = vec![home];
    while let Some(package) = open.pop() {
        if packages.len() == MAX_PACKAGES || packages.contains(&package) {
            continue;
        }
        let manifest = manifest(&package);
        let lists = ["dependencies", "devDependencies", "peerDependencies", "optionalDependencies"];
        let names = lists.iter().filter_map(|list| manifest[list].as_object()).flat_map(|list| list.keys());
        open.extend(names.filter_map(|name| linked(name, &package)));
        packages.insert(package);
    }
    packages
}

/// Whether a build wrote the file, by its place in its own package.
fn is_output(file: &Path) -> bool {
    let name = home(file).and_then(|home| file.strip_prefix(home).ok().map(Path::to_path_buf));
    !is_installed(file) && is_built(&name.as_deref().unwrap_or(file).to_string_lossy())
}

/// The packages of which these files are the output of a build.
pub(super) fn built_parts<'a>(files: impl IntoIterator<Item = &'a PathBuf>) -> Vec<BuiltPart> {
    let mut parts = BTreeMap::<PathBuf, Vec<&PathBuf>>::new();
    for file in files.into_iter().filter(|file| is_output(file)) {
        parts.entry(home(file).unwrap_or_default()).or_default().push(file);
    }
    parts.into_iter().map(|(package, files)| built_part(&package, newest(files))).collect()
}

/// `written` is the newest file that is used of its output.
pub(super) fn built_part(package: &Path, written: Option<SystemTime>) -> BuiltPart {
    let mut linked = workspace(package);
    linked.remove(package);
    BuiltPart { package: file_key(package), linked: keys(&linked), written, newest: output_written(package) }
}

/// The packages that are linked to this one and that others load as a build left them.
pub(super) fn built_neighbors(folder: &Path) -> Vec<BuiltPart> {
    let own = home(folder);
    let neighbors = workspace(folder).into_iter().filter(|package| Some(package) != own.as_ref());
    let entries = neighbors.filter_map(|package| {
        let entry = entry(manifest(&package)["name"].as_str()?, &package)?;
        entry.is_file().then_some(entry)
    });
    built_parts(&entries.collect::<Vec<_>>())
}

/// When the newest output of a package was written.
pub(super) fn output_written(package: &Path) -> Option<SystemTime> {
    OUTPUTS.iter().filter_map(|name| newest_below(&package.join(name))).max()
}

/// The newest file in the folder and the folders right below it.
pub(super) fn newest_below(folder: &Path) -> Option<SystemTime> {
    const MAX_ENTRIES: usize = 500;
    let list = |folder: &Path| {
        let entries = folder.read_dir().into_iter().flatten().flatten();
        entries.map(|entry| entry.path()).take(MAX_ENTRIES).collect::<Vec<_>>()
    };
    let (folders, mut files): (Vec<_>, Vec<_>) = list(folder).into_iter().partition(|path| path.is_dir());
    files.extend(folders.iter().flat_map(|folder| list(folder)).filter(|path| path.is_file()));
    newest(&files)
}
