//! Owns reading packages from a Cargo workspace: names, members, local dependency edges and
//! the overrides and lock entries that decide which local copy a build uses.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use super::configuration::ConfigReadBudget;
use super::configuration::config_exists;
use super::configuration::read_toml_with_limits;

const GRAPH_MAX_FILES: usize = 1024;
const GRAPH_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Parsed manifests of one resolution, each read once.
#[derive(Default)]
pub(super) struct Manifests {
    budget: ConfigReadBudget,
    parsed: HashMap<PathBuf, Arc<toml::Value>>,
}

impl Manifests {
    pub(super) fn read(&mut self, path: &Path) -> Result<Arc<toml::Value>, String> {
        if let Some(doc) = self.parsed.get(path) {
            return Ok(Arc::clone(doc));
        }
        let doc = Arc::new(read_toml_with_limits(
            path,
            &mut self.budget,
            GRAPH_MAX_FILES,
            GRAPH_MAX_BYTES,
        )?);
        self.parsed.insert(path.to_path_buf(), Arc::clone(&doc));
        Ok(doc)
    }

    /// The manifest in `directory`; `Some(None)` when it has none.
    pub(super) fn read_in(&mut self, directory: &Path) -> Option<Option<Arc<toml::Value>>> {
        let path = directory.join("Cargo.toml");
        if !config_exists(&path).ok()? {
            return Some(None);
        }
        self.read(&path).ok().map(Some)
    }
}

/// Bounds the paths that one resolution may look at.
pub(super) struct PathBudget {
    entries_left: usize,
    bytes_left: usize,
}

impl Default for PathBudget {
    fn default() -> Self {
        Self { entries_left: 16_384, bytes_left: 16 * 1024 * 1024 }
    }
}

impl PathBudget {
    pub(super) fn charge(&mut self, path: &Path) -> Option<()> {
        self.entries_left = self.entries_left.checked_sub(1)?;
        self.bytes_left = self.bytes_left.checked_sub(path.as_os_str().len())?;
        Some(())
    }
}

/// The root manifest that a package can inherit dependencies from.
#[derive(Clone, Copy)]
pub(super) struct WorkspaceManifest<'a> {
    pub(super) root: &'a Path,
    pub(super) doc: &'a toml::Value,
}

impl<'a> WorkspaceManifest<'a> {
    pub(super) fn dependencies(self) -> Option<&'a toml::Value> {
        self.doc.get("workspace")?.get("dependencies")
    }

    /// Directories of the packages that `doc`, the manifest in `directory`, names
    /// by path for any target platform. `None` when an inherited dependency is not declared.
    pub(super) fn local_dependencies(
        self,
        doc: &toml::Value,
        directory: &Path,
        include_dev: bool,
    ) -> Option<Vec<PathBuf>> {
        let mut found = Vec::new();
        for (name, dependency) in declared_dependencies(doc, include_dev) {
            let value = self.described(name, dependency)?;
            if let Some(path) = value.get("path").and_then(toml::Value::as_str) {
                found.push((if is_inherited(dependency) { self.root } else { directory }).join(path));
            }
        }
        Some(found)
    }

    /// The package names behind everything that `doc` declares, also when it renames them.
    pub(super) fn dependency_names(self, doc: &toml::Value, include_dev: bool) -> impl Iterator<Item = String> {
        declared_dependencies(doc, include_dev).map(move |(name, dependency)| {
            let renamed = self.described(name, dependency).and_then(|value| value.get("package")?.as_str());
            renamed.unwrap_or(name).to_owned()
        })
    }

    /// The table that describes a dependency. `None` when it is inherited but not declared.
    fn described<'d>(self, name: &str, dependency: &'d toml::Value) -> Option<&'d toml::Value>
    where
        'a: 'd,
    {
        if is_inherited(dependency) { self.dependencies()?.get(name) } else { Some(dependency) }
    }
}

fn declared_dependencies(doc: &toml::Value, include_dev: bool) -> impl Iterator<Item = (&String, &toml::Value)> {
    let targets = doc.get("target").and_then(toml::Value::as_table).into_iter().flat_map(|targets| targets.values());
    std::iter::once(doc).chain(targets).flat_map(move |table| {
        ["dependencies", "build-dependencies", "dev-dependencies"]
            .into_iter()
            .filter(move |kind| *kind != "dev-dependencies" || include_dev)
            .filter_map(|kind| table.get(kind)?.as_table())
            .flatten()
    })
}

fn is_inherited(dependency: &toml::Value) -> bool {
    dependency.get("workspace").and_then(toml::Value::as_bool) == Some(true)
}

pub(super) fn inherits_dependency(doc: &toml::Value, include_dev: bool) -> bool {
    declared_dependencies(doc, include_dev).any(|(_, dependency)| is_inherited(dependency))
}

pub(super) fn package_name(doc: &toml::Value) -> Option<&str> {
    doc.get("package")?.get("name")?.as_str()
}

/// Names and paths of the local packages that replace published ones, from the `[patch]`
/// and `[replace]` tables of a root manifest or a configuration file.
pub(super) fn local_overrides(doc: &toml::Value) -> impl Iterator<Item = (&str, &str)> {
    let table = |key: &str| doc.get(key).and_then(toml::Value::as_table).into_iter().flatten();
    table("patch")
        .filter_map(|(_, source)| source.as_table())
        .flatten()
        .chain(table("replace"))
        .filter_map(|(key, value)| {
            let renamed = value.get("package").and_then(toml::Value::as_str);
            // `[replace]` adds the version to the name.
            let name = renamed.or_else(|| key.split([':', '@']).next()).unwrap_or(key);
            Some((name, value.get("path")?.as_str()?))
        })
}

/// What a `Cargo.lock` records for some packages, over every feature, target and version.
pub(super) struct LockedPackages<'a> {
    dependencies: BTreeMap<&'a str, Vec<&'a str>>,
    reached: BTreeSet<&'a str>,
    /// Overrides that Cargo resolved without using them.
    unused: BTreeSet<&'a str>,
}

impl<'a> LockedPackages<'a> {
    /// What `roots` use, directly or through `declared`, their dependencies as written now.
    /// `None` when `lock` does not record every package of `roots`.
    pub(super) fn read(
        lock: &'a toml::Value,
        roots: &BTreeSet<String>,
        declared: &BTreeSet<String>,
    ) -> Option<Self> {
        let mut dependencies = BTreeMap::<_, Vec<_>>::new();
        for package in lock.get("package")?.as_array()? {
            let entries = package.get("dependencies").and_then(toml::Value::as_array).into_iter().flatten();
            // An entry adds the version and source when the name alone is ambiguous.
            let names = entries.filter_map(|entry| entry.as_str()?.split(' ').next());
            dependencies.entry(package.get("name")?.as_str()?).or_default().extend(names);
        }
        let recorded = |name: &String| dependencies.get_key_value(name.as_str()).map(|(name, _)| *name);
        let mut pending = roots.iter().map(recorded).collect::<Option<Vec<_>>>()?;
        pending.extend(declared.iter().filter_map(recorded));
        let mut reached = BTreeSet::new();
        while let Some(name) = pending.pop() {
            if reached.insert(name) {
                pending.extend(dependencies.get(name).into_iter().flatten().copied());
            }
        }
        // A dependency written after the lock file can put such an override to use.
        let unused = lock.get("patch").and_then(|patch| patch.get("unused")?.as_array())
            .into_iter().flatten()
            .filter_map(|package| package.get("name")?.as_str())
            .filter(|name| !declared.contains(*name))
            .collect();
        Some(Self { dependencies, reached, unused })
    }

    /// False only for a package that the lock file records and the roots do not use.
    pub(super) fn can_reach(&self, name: &str) -> bool {
        self.reached.contains(name)
            || !self.dependencies.contains_key(name) && !self.unused.contains(name)
    }
}

enum MemberComponent<'a> {
    Literal(&'a std::ffi::OsStr),
    Pattern(glob::Pattern),
    Recursive,
}

/// Offer the manifest of each path that `member` names to `matches`, and stop at
/// the first one it accepts. A visitor that accepts none sees them all.
pub(super) fn find_workspace_member(
    workspace: &Path,
    member: &str,
    charge: &mut impl FnMut(&Path) -> Option<()>,
    matches: &mut impl FnMut(&Path) -> bool,
) -> Option<Option<PathBuf>> {
    if !member.contains(['*', '?', '[']) {
        let manifest = workspace.join(member).join("Cargo.toml");
        charge(&manifest)?;
        return Some(matches(&manifest).then_some(manifest));
    }
    // Validate the complete expression, including placement of recursive **.
    glob::Pattern::new(member).ok()?;
    let components = Path::new(member).components().map(|component| {
        let value = component.as_os_str();
        let text = value.to_str()?;
        Some(match text {
            "**" => MemberComponent::Recursive,
            text if text.contains(['*', '?', '[']) => MemberComponent::Pattern(glob::Pattern::new(text).ok()?),
            _ => MemberComponent::Literal(value),
        })
    }).collect::<Option<Vec<_>>>()?;
    // glob::glob buffers/sorts directory entries before yielding a match.
    // Charge entries as they are read (even if they do not match), and stop
    // as soon as the package is found rather than materializing the glob.
    walk_member_glob(workspace, &components, 0, charge, matches)
}

fn walk_member_glob(
    directory: &Path,
    components: &[MemberComponent<'_>],
    depth: usize,
    charge: &mut impl FnMut(&Path) -> Option<()>,
    matches: &mut impl FnMut(&Path) -> bool,
) -> Option<Option<PathBuf>> {
    if depth >= 128 { return None; }
    let Some((component, rest)) = components.split_first() else {
        let manifest = directory.join("Cargo.toml");
        charge(&manifest)?;
        return Some(matches(&manifest).then_some(manifest));
    };
    if let MemberComponent::Literal(part) = component {
        let directory = directory.join(part);
        charge(&directory)?;
        return walk_member_glob(&directory, rest, depth + 1, charge, matches);
    }
    if matches!(component, MemberComponent::Recursive)
        && let Some(found) = walk_member_glob(directory, rest, depth + 1, charge, matches)?
    {
        return Some(Some(found));
    }
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Some(None),
        Err(_) => return None,
    };
    for entry in entries {
        let entry = entry.ok()?;
        let path = entry.path();
        charge(&path)?;
        if let MemberComponent::Pattern(pattern) = component
            && !pattern.matches_path(Path::new(&entry.file_name()))
        {
            continue;
        }
        if !path.is_dir() { continue; }
        let next = if matches!(component, MemberComponent::Recursive) { components } else { rest };
        if let Some(found) = walk_member_glob(&path, next, depth + 1, charge, matches)? {
            return Some(Some(found));
        }
    }
    Some(None)
}
