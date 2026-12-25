//! Manifest metadata can narrow a lexical name census, never certify a
//! consumer. Unknown or external ownership falls back to the whole checkout.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use super::{DEPTH_LIMIT, diagnostic_read, guarded_metadata, key, pruned, valid_path};

const MANIFEST: &str = "Cargo.toml";
const MAX_METADATA: usize = 32 * 1024;

pub(super) fn prefix(root: &Path, inputs: &BTreeSet<String>) -> Option<String> {
    let mut owner = None;
    for path in inputs {
        if !valid_path(path) || !path.ends_with(".rs") {
            return None;
        }
        let project = project_root(root, path)?;
        if project == root || !root.join(path).starts_with(&project)
            || owner.as_ref().is_some_and(|prior| prior != &project)
        {
            return None;
        }
        owner = Some(project);
    }
    let owner = owner?;
    let prefix = owner.strip_prefix(root).ok()?.to_str()?.replace('\\', "/");
    if !valid_path(&prefix) || prefix.split('/').count() >= DEPTH_LIMIT
        || prefix.match_indices('/').any(|(i, _)| pruned(&key(&prefix[..i])))
        || pruned(&key(&prefix))
    {
        return None;
    }
    let manifest = manifest(&owner)?;
    (manifest.get("workspace").is_some_and(toml::Value::is_table)
        || manifest.get("package").is_some_and(|package| {
            package.get("name").is_some_and(toml::Value::is_str) && package.get("workspace").is_none()
        })).then_some(prefix)
}

fn manifest(dir: &Path) -> Option<toml::Value> {
    let bytes = diagnostic_read(dir, MANIFEST, MAX_METADATA)?;
    toml::from_str(std::str::from_utf8(&bytes).ok()?).ok()
}

fn project_root(checkout: &Path, relative_source: &str) -> Option<PathBuf> {
    let path = checkout.join(relative_source);
    let mut nearest = None;
    for dir in path.parent()?.ancestors().take_while(|dir| dir.starts_with(checkout)) {
        match guarded_metadata(dir, MANIFEST) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
            Ok(_) => {}
        }
        let metadata = manifest(dir)?;
        if metadata.get("workspace").is_some() {
            return Some(dir.to_path_buf());
        }
        if let Some(pointer) = metadata.get("package").and_then(|package| package.get("workspace")) {
            return join_local(dir, pointer.as_str()?).filter(|owner| owner.starts_with(checkout));
        }
        nearest.get_or_insert_with(|| dir.to_path_buf());
    }
    nearest
}

fn join_local(base: &Path, relative: &str) -> Option<PathBuf> {
    if relative.is_empty() || relative.contains('\\') {
        return None;
    }
    let mut path = base.to_path_buf();
    for part in Path::new(relative).components() {
        match part {
            Component::Normal(part) if part.to_str().is_some_and(valid_path) => path.push(part),
            Component::ParentDir
                if path
                    .parent()
                    .is_some_and(|parent| parent.parent().is_some()) =>
            {
                path.pop();
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(path)
}
