//! A closed workspace's independent expected package, target and input set.
//!
//! Cargo's actual target records must cover this set exactly. Check output
//! cannot reveal arbitrary file reads by build scripts, proc macros, or
//! include-like macros. Those inputs and conditional Rust source require
//! native input/variant receipts. An optional dependency may disappear
//! only for units that cannot refer to it, or are feature-gated off.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use serde::Deserialize;
use sha2::Digest;
use sha2::Sha256;

use super::CargoMessage;
use super::Hash;
use super::LOCKFILE;
use super::MANIFEST;
use super::MAX_METADATA;
use super::MAX_RECORDS;
use super::MAX_SOURCE;
use super::TargetUnit;
use super::absent;
use super::bounded_entries;
use super::frame;
use super::inventory;
use super::is_absent;
use super::metadata_path;
use super::no_cargo_directory_config;
use super::ordinary;
use super::package_id;
use super::plain_name;
use super::plain_version;
use super::same_path;

const MAX_PACKAGES: usize = 32;
const MAX_TARGETS: usize = 128;
const MAX_INPUTS: usize = 256;
const MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
struct Manifest {
    package: Option<Package>,
    workspace: Option<Workspace>,
    lib: Option<Target>,
    bin: Vec<Target>,
    example: Vec<Target>,
    features: BTreeMap<String, Vec<String>>,
    dependencies: BTreeMap<String, Dependency>,
    // This data is consumed by Cargo itself and does not introduce files.
    #[serde(rename = "lints")]
    _lints: Option<toml::Value>,
    #[serde(rename = "profile")]
    _profile: Option<toml::Value>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
struct Workspace {
    members: Vec<String>,
    exclude: Vec<String>,
    #[serde(rename = "default-members")]
    _default_members: Vec<String>,
    #[serde(rename = "resolver")]
    _resolver: Option<String>,
    package: WorkspacePackage,
    dependencies: BTreeMap<String, Dependency>,
    #[serde(rename = "lints")]
    _lints: Option<toml::Value>,
    #[serde(rename = "metadata")]
    _metadata: Option<toml::Value>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
struct WorkspacePackage {
    #[serde(rename = "readme")]
    _readme: Option<toml::Value>,
    #[serde(rename = "license-file")]
    _license_file: Option<toml::Value>,
    #[serde(rename = "include")]
    _include: Option<toml::Value>,
    #[serde(rename = "exclude")]
    _exclude: Option<toml::Value>,
    version: Option<String>,
    edition: Option<String>,
    #[serde(rename = "rust-version")]
    _rust_version: Option<String>,
    #[serde(rename = "authors")]
    _authors: Option<toml::Value>,
    #[serde(rename = "description")]
    _description: Option<toml::Value>,
    #[serde(rename = "documentation")]
    _documentation: Option<toml::Value>,
    #[serde(rename = "homepage")]
    _homepage: Option<toml::Value>,
    #[serde(rename = "keywords")]
    _keywords: Option<toml::Value>,
    #[serde(rename = "categories")]
    _categories: Option<toml::Value>,
    #[serde(rename = "license")]
    _license: Option<toml::Value>,
    #[serde(rename = "publish")]
    _publish: Option<toml::Value>,
    #[serde(rename = "repository")]
    _repository: Option<toml::Value>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Value<T> {
    Explicit(T),
    Inherited(Inherited),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Inherited {
    workspace: bool,
}

impl<T> Value<T> {
    fn resolve<'a>(&'a self, scope: Option<&'a T>) -> Option<&'a T> {
        match self {
            Self::Explicit(value) => Some(value),
            Self::Inherited(inherited) => inherited.workspace.then_some(scope).flatten(),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
struct Package {
    #[serde(rename = "readme")]
    _readme: Option<toml::Value>,
    #[serde(rename = "license-file")]
    _license_file: Option<toml::Value>,
    #[serde(rename = "include")]
    _include: Option<toml::Value>,
    #[serde(rename = "exclude")]
    _exclude: Option<toml::Value>,
    name: String,
    version: Option<Value<String>>,
    edition: Option<Value<String>>,
    #[serde(rename = "rust-version")]
    _rust_version: Option<Value<String>>,
    build: Option<bool>,
    workspace: Option<String>,
    #[serde(rename = "resolver")]
    _resolver: Option<String>,
    autolib: Option<bool>,
    autobins: Option<bool>,
    autoexamples: Option<bool>,
    autotests: Option<bool>,
    autobenches: Option<bool>,
    #[serde(rename = "default-run")]
    _default_run: Option<String>,
    #[serde(rename = "authors")]
    _authors: Option<toml::Value>,
    #[serde(rename = "description")]
    _description: Option<toml::Value>,
    #[serde(rename = "documentation")]
    _documentation: Option<toml::Value>,
    #[serde(rename = "homepage")]
    _homepage: Option<toml::Value>,
    #[serde(rename = "keywords")]
    _keywords: Option<toml::Value>,
    #[serde(rename = "categories")]
    _categories: Option<toml::Value>,
    #[serde(rename = "license")]
    _license: Option<toml::Value>,
    #[serde(rename = "publish")]
    _publish: Option<toml::Value>,
    #[serde(rename = "repository")]
    _repository: Option<toml::Value>,
    #[serde(rename = "metadata")]
    _metadata: Option<toml::Value>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
struct Target {
    name: Option<String>,
    path: Option<String>,
    edition: Option<String>,
    crate_type: Option<Vec<String>>,
    proc_macro: bool,
    required_features: Vec<String>,
    #[serde(rename = "test")]
    _test: Option<bool>,
    #[serde(rename = "doctest")]
    _doctest: Option<bool>,
    #[serde(rename = "bench")]
    _bench: Option<bool>,
    #[serde(rename = "doc")]
    _doc: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
struct Dependency {
    path: Option<String>,
    package: Option<String>,
    workspace: Option<bool>,
    version: Option<String>,
    optional: bool,
    // Cargo's own manifest contract: editions before 2024 still accept `default_features`.
    #[serde(rename = "default-features", alias = "default_features")]
    _default_features: Option<bool>,
    #[serde(rename = "features")]
    _features: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lockfile {
    version: u32,
    package: Vec<LockedPackage>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LockedPackage {
    name: String,
    version: String,
    #[serde(default)]
    dependencies: Vec<String>,
}

#[derive(Clone, Debug)]
pub(super) struct Source {
    pub(super) revision: Hash,
    files: BTreeSet<String>,
    packages: BTreeMap<PathBuf, PackageUnits>,
    required_fresh: BTreeSet<PathBuf>,
}

#[derive(Clone, Debug)]
struct PackageUnits {
    name: String,
    version: String,
    features: BTreeMap<String, Vec<String>>,
    deps: BTreeMap<String, Edge>,
    targets: Vec<Unit>,
}

#[derive(Clone, Debug)]
struct Edge {
    dir: PathBuf,
    package: String,
    optional: bool,
}

#[derive(Clone, Debug)]
struct Unit {
    kind: Kind,
    name: String,
    src: PathBuf,
    edition: String,
    required_features: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Lib,
    Bin,
    Example,
}

impl Kind {
    fn cargo_kind(self) -> &'static str {
        match self {
            Self::Lib => "lib",
            Self::Bin => "bin",
            Self::Example => "example",
        }
    }

    fn crate_type(self) -> &'static str {
        match self {
            Self::Lib => "lib",
            Self::Bin | Self::Example => "bin",
        }
    }
}

impl Source {
    pub(super) fn capture(root: &Path, affected: &BTreeSet<String>) -> Option<Self> {
        if affected.is_empty() {
            return None;
        }
        check_root(root)?;
        let mut files = Inputs::default();
        let mut root_manifest = files.manifest(root, &root.join(MANIFEST))?;
        let workspace = root_manifest.workspace.take()?;
        let exclude = member_dirs(root, &workspace.exclude, false)?;
        let mut pending = member_dirs(root, &workspace.members, true)?;
        pending.retain(|member| !exclude.contains(member));
        // A root package is selected irrespective of default-members.
        let mut root_package = root_manifest.package.is_some().then_some(root_manifest);
        if root_package.is_some() {
            pending.insert(root.to_path_buf());
        } else {
            pending.remove(root);
        }

        let lock: Lockfile = toml::from_str(
            std::str::from_utf8(files.read(root, &root.join(LOCKFILE), MAX_METADATA)?).ok()?,
        )
        .ok()?;
        if lock.version != 4 || lock.package.len() > MAX_PACKAGES {
            return None;
        }

        let mut packages = BTreeMap::new();

        while let Some(dir) = pending.pop_first() {
            if packages.contains_key(&dir) {
                continue;
            }
            if packages.len() == MAX_PACKAGES || exclude.contains(&dir) {
                return None;
            }
            for ancestor in dir.ancestors().take_while(|ancestor| *ancestor != root) {
                no_cargo_directory_config(ancestor)?;
                absent(&ancestor.join("rust-toolchain"))?;
                absent(&ancestor.join("rust-toolchain.toml"))?;
            }
            check_dlls(&dir)?;
            let member = if same_path(&dir, root) {
                root_package.take()?
            } else {
                let member = files.manifest(root, &dir.join(MANIFEST))?;
                if member.workspace.is_some() {
                    return None;
                }
                member
            };
            let package = member.package.as_ref()?;
            if let Some(pointer) = &package.workspace
                && !same_path(&join_local(&dir, pointer)?, root)
            {
                return None;
            }
            if package.build != Some(false) {
                absent(&dir.join("build.rs"))?;
            }
            if package.autotests != Some(false) {
                absent(&dir.join("tests"))?;
            }
            if package.autobenches != Some(false) {
                absent(&dir.join("benches"))?;
            }

            let version = match &package.version {
                Some(v) => v.resolve(workspace.package.version.as_ref())?.as_str(),
                None => "0.0.0",
            };
            let edition = match &package.edition {
                Some(v) => v.resolve(workspace.package.edition.as_ref())?.as_str(),
                None => "2015",
            };
            if !plain_name(&package.name) || !plain_version(version) || !valid_edition(edition) {
                return None;
            }
            let mut deps = BTreeMap::new();
            for (alias, dep) in &member.dependencies {
                if !plain_name(alias) {
                    return None;
                }
                let (base, spec) = match dep.workspace {
                    Some(true)
                        if dep.path.is_none() && dep.package.is_none() && dep.version.is_none() =>
                    {
                        let shared = workspace.dependencies.get(alias)?;
                        if shared.optional || shared.workspace.is_some() {
                            return None;
                        }
                        (root, shared)
                    }
                    None => (dir.as_path(), dep),
                    _ => return None,
                };
                let target_name = spec.package.as_deref().unwrap_or(alias);
                if !plain_name(target_name) {
                    return None;
                }
                let path = join_local(base, spec.path.as_deref()?)?;
                if !within(root, &path) || same_path(&path, &dir) {
                    return None;
                }
                deps.insert(
                    alias.clone(),
                    Edge {
                        dir: path.clone(),
                        package: target_name.to_owned(),
                        optional: dep.optional,
                    },
                );
                // Cargo includes path dependencies under the workspace root
                // unless excluded. Excluded packages have different feature
                // semantics and cannot be silently treated as members.
                if !packages.contains_key(&path) {
                    pending.insert(path);
                }
            }
            if pending.len() > MAX_PACKAGES {
                return None;
            }

            let features = features(&deps, &member.features)?;
            let targets = targets(&dir, &member, edition, &features)?;
            if targets.is_empty() {
                return None;
            }
            packages.insert(
                dir,
                PackageUnits {
                    name: package.name.clone(),
                    version: version.to_owned(),
                    features,
                    deps,
                    targets,
                },
            );
        }
        let target_count: usize = packages.values().map(|p| p.targets.len()).sum();
        if target_count == 0 || target_count > MAX_TARGETS {
            return None;
        }

        // Registry/git packages and hidden/unbound dependencies cannot be
        // smuggled through a lockfile accepted only on its byte identity.
        let names: BTreeSet<_> = packages
            .values()
            .map(|package| package.name.as_str())
            .collect();
        let mut locked_names = BTreeSet::new();
        if names.len() != packages.len() || names.len() != lock.package.len() {
            return None;
        }
        for locked in &lock.package {
            let package = packages
                .values()
                .find(|package| package.name == locked.name)?;
            let expected_deps = package
                .deps
                .values()
                .map(|edge| {
                    let dep = packages.get(&edge.dir)?;
                    (dep.name == edge.package
                        && dep.targets.iter().any(|unit| unit.kind == Kind::Lib))
                    .then_some(dep.name.as_str())
                })
                .collect::<Option<BTreeSet<_>>>()?;
            let actual_deps: BTreeSet<_> = locked.dependencies.iter().map(String::as_str).collect();
            if locked.version != package.version
                || expected_deps != actual_deps
                || actual_deps.len() != locked.dependencies.len()
                || !locked_names.insert(&locked.name)
            {
                return None;
            }
        }

        // Resolve aliases only after the exact graph is known. A library
        // with an explicit name can differ from the dependency's package
        // key; neither spelling proves independence on its own.
        let mut discovered = BTreeSet::new();
        let mut required_fresh = BTreeSet::new();
        let deadline = Instant::now() + Duration::from_millis(500);
        for (dir, package) in &packages {
            let mut rust_inputs = BTreeSet::new();
            for target in &package.targets {
                let enabled = activated_optional(
                    &package.features,
                    target.required_features.iter().map(String::as_str),
                )?;
                let mut unavailable_externs = BTreeSet::new();
                for (alias, edge) in &package.deps {
                    if edge.optional && !enabled.contains(alias.as_str()) {
                        unavailable_externs.insert(alias.replace('-', "_"));
                        let lib = packages
                            .get(&edge.dir)?
                            .targets
                            .iter()
                            .find(|unit| unit.kind == Kind::Lib)?;
                        unavailable_externs.insert(lib.name.replace('-', "_"));
                    }
                }
                visit_modules(
                    root,
                    &target.src,
                    target.src.parent()?,
                    &mut files,
                    &mut rust_inputs,
                    deadline,
                    &mut BTreeSet::new(),
                    &unavailable_externs,
                )?;
            }
            if !affected.is_disjoint(&rust_inputs) {
                required_fresh.insert(dir.clone());
            }
            discovered.extend(rust_inputs);
        }
        if !affected.is_subset(&discovered) {
            return None;
        }

        // Reverse edges select affected consumers. Then close forward over
        // their prerequisites, whose metadata they can actually consume. A
        // warm artifact outside both closures is not evidence for the repair.
        loop {
            let before = required_fresh.len();
            for (dir, package) in &packages {
                if package
                    .deps
                    .values()
                    .any(|edge| required_fresh.contains(&edge.dir))
                {
                    required_fresh.insert(dir.clone());
                }
            }
            if required_fresh.len() == before {
                break;
            }
        }
        let mut work: Vec<_> = required_fresh.iter().cloned().collect();
        while let Some(dir) = work.pop() {
            for edge in packages.get(&dir)?.deps.values() {
                if required_fresh.insert(edge.dir.clone()) {
                    work.push(edge.dir.clone());
                }
            }
        }

        let mut digest = Sha256::new();
        for (path, bytes) in &files.data {
            frame(&mut digest, path.as_bytes());
            frame(&mut digest, bytes);
        }
        // Bind discovery as well as bytes: an implicit target appearing or
        // disappearing changes proof even when it shares existing sources.
        for package in packages.values() {
            for target in &package.targets {
                frame(&mut digest, target.kind.cargo_kind().as_bytes());
                frame(&mut digest, target.name.as_bytes());
                frame(&mut digest, target.src.to_str()?.as_bytes());
                frame(&mut digest, target.edition.as_bytes());
            }
        }

        Some(Self {
            revision: digest.finalize().into(),
            files: files.data.into_keys().collect(),
            packages,
            required_fresh,
        })
    }

    pub(super) fn paths(&self, root: &Path) -> Vec<PathBuf> {
        self.files.iter().map(|path| root.join(path)).collect()
    }

    pub(super) fn has_examples(&self) -> bool {
        self.packages
            .values()
            .any(|pkg| pkg.targets.iter().any(|unit| unit.kind == Kind::Example))
    }

    pub(super) fn accept(&self, root: &Path, stdout: &str) -> bool {
        let mut seen = BTreeSet::new();
        let mut output_paths = BTreeSet::new();
        let mut finished = false;
        for (index, line) in stdout.lines().enumerate() {
            if index >= MAX_RECORDS || finished {
                return false;
            }
            let Ok(record) = serde_json::from_str::<CargoMessage>(line) else {
                return false;
            };
            match record {
                CargoMessage::CompilerArtifact {
                    unit,
                    profile,
                    features,
                    filenames,
                    executable: (),
                    fresh,
                } => {
                    let Some((dir, package, target)) = self.target(root, &unit) else {
                        return false;
                    };
                    let active_features: BTreeSet<_> = features.iter().cloned().collect();
                    if (fresh && self.required_fresh.contains(dir))
                        || profile.test
                        || active_features.len() != features.len()
                        || !active_features.iter().eq(package.features.keys())
                        || filenames.len() != 1
                        || !metadata_path(root, &filenames[0], target.kind == Kind::Example)
                        || !output_paths.insert(filenames[0].to_ascii_lowercase())
                        || !seen.insert((dir, target.kind, target.name.as_str()))
                    {
                        return false;
                    }
                }
                CargoMessage::CompilerMessage { unit, message } => {
                    if self.target(root, &unit).is_none()
                        || !matches!(message.level.as_str(), "warning" | "note" | "help")
                    {
                        return false;
                    }
                }
                CargoMessage::BuildFinished { success } => {
                    if !success {
                        return false;
                    }
                    finished = true;
                }
            }
        }
        finished
            && seen.len()
                == self
                    .packages
                    .values()
                    .map(|pkg| pkg.targets.len())
                    .sum::<usize>()
    }

    fn target(&self, root: &Path, unit: &TargetUnit) -> Option<(&Path, &PackageUnits, &Unit)> {
        let manifest = Path::new(&unit.manifest_path);
        let dir = manifest.parent()?;
        if !within(root, dir) || !same_path(manifest, &dir.join(MANIFEST)) {
            return None;
        }
        // The native URL and manifest can differ in drive-letter spelling.
        let (dir, package) = self
            .packages
            .iter()
            .find(|(path, _)| same_path(dir, path))?;
        if !package_id(&unit.package_id, dir, &package.name, &package.version) {
            return None;
        }
        let target = &unit.target;
        let expected = package.targets.iter().find(|expected| {
            target.name == expected.name
                && target.edition == expected.edition
                && target.kind == [expected.kind.cargo_kind()]
                && target.crate_types == [expected.kind.crate_type()]
                && same_path(Path::new(&target.src_path), &expected.src)
        })?;
        Some((dir, package, expected))
    }
}

#[derive(Default)]
struct Inputs {
    data: BTreeMap<String, Vec<u8>>,
    bytes: usize,
}

impl Inputs {
    fn manifest(&mut self, root: &Path, path: &Path) -> Option<Manifest> {
        toml::from_str(std::str::from_utf8(self.read(root, path, MAX_METADATA)?).ok()?).ok()
    }

    fn read(&mut self, root: &Path, path: &Path, limit: usize) -> Option<&[u8]> {
        ordinary(path, false)?;
        let key = relative(root, path)?;
        if !self.data.contains_key(&key) {
            if self.data.len() >= MAX_INPUTS {
                return None;
            }
            let bytes = inventory::diagnostic_read(root, &key, limit)?;
            self.bytes = self.bytes.checked_add(bytes.len())?;
            if self.bytes > MAX_BYTES {
                return None;
            }
            self.data.insert(key.clone(), bytes);
        }
        self.data.get(&key).map(Vec::as_slice)
    }
}

fn check_root(root: &Path) -> Option<()> {
    ordinary(root, true)?;
    for ancestor in root.ancestors() {
        no_cargo_directory_config(ancestor)?;
        absent(&ancestor.join("rust-toolchain"))?;
        absent(&ancestor.join("rust-toolchain.toml"))?;
    }
    for path in [
        "target",
        "target/debug",
        "target/debug/deps",
        "target/debug/examples",
    ] {
        let output = root.join(path);
        if !is_absent(&output)? {
            ordinary(&output, true)?;
        }
    }
    check_dlls(root)
}

fn check_dlls(dir: &Path) -> Option<()> {
    bounded_entries(dir)?
        .iter()
        .all(|entry| {
            !entry
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"))
        })
        .then_some(())
}

fn valid_edition(edition: &str) -> bool {
    matches!(edition, "2015" | "2018" | "2021" | "2024")
}

fn within(root: &Path, path: &Path) -> bool {
    path.ancestors().any(|ancestor| same_path(root, ancestor))
}

fn relative(root: &Path, path: &Path) -> Option<String> {
    Some(path.strip_prefix(root).ok()?.to_str()?.replace('\\', "/"))
}

pub(super) fn join_local(base: &Path, relative: &str) -> Option<PathBuf> {
    if relative.is_empty() || relative.contains('\\') {
        return None;
    }
    let mut path = base.to_path_buf();
    for part in Path::new(relative).components() {
        match part {
            Component::Normal(part) if super::safe_component(part.to_str()) => path.push(part),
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

// Cargo's '*' is sufficient for the common crates/* layout. Reject other
// wildcard forms rather than translating them to a narrower set.
fn member_dirs(root: &Path, patterns: &[String], require_match: bool) -> Option<BTreeSet<PathBuf>> {
    let mut dirs = BTreeSet::new();
    for raw in patterns {
        let pattern = raw.strip_prefix("./").unwrap_or(raw).trim_end_matches('/');
        if matches!(pattern, "" | ".") {
            if !matches!(raw.as_str(), "." | "./") {
                return None;
            }
            dirs.insert(root.to_path_buf());
            continue;
        }
        let mut prefixes = BTreeSet::from([root.to_path_buf()]);
        let mut components = pattern.split('/').peekable();
        while let Some(component) = components.next() {
            let mut next = BTreeSet::new();
            for path in &prefixes {
                if component == "*" {
                    ordinary(path, true)?;
                    for child in bounded_entries(path)? {
                        let metadata = std::fs::symlink_metadata(&child).ok()?;
                        if super::reparse(&metadata) {
                            return None;
                        }
                        if metadata.is_dir()
                            && (components.peek().is_some() || !is_absent(&child.join(MANIFEST))?)
                        {
                            next.insert(child);
                        }
                    }
                } else {
                    if matches!(component, "" | "." | "..")
                        || component.contains(['[', ']', '?', '*', '\\'])
                        || !super::safe_component(Some(component))
                    {
                        return None;
                    }
                    next.insert(path.join(component));
                }
            }
            if next.len() > MAX_PACKAGES {
                return None;
            }
            prefixes = next;
        }
        if require_match && prefixes.is_empty() {
            return None;
        }
        dirs.extend(prefixes);
        if dirs.len() > MAX_PACKAGES {
            return None;
        }
    }
    Some(dirs)
}

// Cargo declares an implicit feature for an optional dependency unless a
// dep: reference deliberately hides it. An explicit local feature of the
// same name takes precedence. Native all-features artifacts must contain
// exactly the resulting feature names, not only the manifest table keys.
fn features(
    deps: &BTreeMap<String, Edge>,
    declared: &BTreeMap<String, Vec<String>>,
) -> Option<BTreeMap<String, Vec<String>>> {
    let mut complete = declared.clone();
    let hidden: BTreeSet<_> = declared
        .values()
        .flatten()
        .filter_map(|feature| feature.strip_prefix("dep:"))
        .collect();
    for (alias, edge) in deps {
        if edge.optional && !hidden.contains(alias.as_str()) {
            complete
                .entry(alias.clone())
                .or_insert_with(|| vec![format!("dep:{alias}")]);
        }
    }
    for feature in complete.values().flatten() {
        if let Some(alias) = feature.strip_prefix("dep:") {
            if !deps.get(alias)?.optional {
                return None;
            }
        } else if let Some((alias, forwarded)) = feature.split_once('/') {
            let alias = alias.strip_suffix('?').unwrap_or(alias);
            if !deps.contains_key(alias) || forwarded.is_empty() || forwarded.contains('/') {
                return None;
            }
        } else if !complete.contains_key(feature) {
            return None;
        }
    }
    let active = activated_optional(&complete, complete.keys().map(String::as_str))?;
    deps.iter()
        .all(|(alias, edge)| !edge.optional || active.contains(alias.as_str()))
        .then_some(())?;
    Some(complete)
}

// A target built whenever ALL its required features are active may refer
// to optional crates that those features activate. Weak dep?/feature
// forwarding can't activate a missing package.
fn activated_optional<'a>(
    features: &'a BTreeMap<String, Vec<String>>,
    roots: impl IntoIterator<Item = &'a str>,
) -> Option<BTreeSet<&'a str>> {
    let mut visited = BTreeSet::new();
    let mut active = BTreeSet::new();
    let mut pending: Vec<_> = roots.into_iter().collect();
    while let Some(name) = pending.pop() {
        if !visited.insert(name) {
            continue;
        }
        for feature in features.get(name)? {
            if let Some(alias) = feature.strip_prefix("dep:") {
                active.insert(alias);
            } else if let Some((alias, _)) = feature.split_once('/') {
                if !alias.ends_with('?') {
                    active.insert(alias);
                }
            } else {
                pending.push(feature.as_str());
            }
        }
    }
    Some(active)
}

fn targets(
    dir: &Path,
    member: &Manifest,
    edition: &str,
    features: &BTreeMap<String, Vec<String>>,
) -> Option<Vec<Unit>> {
    let package = member.package.as_ref()?;
    let mut units = BTreeMap::new();
    let lib_src = dir.join(super::LIB);
    if let Some(spec) = &member.lib {
        let name = package.name.replace('-', "_");
        let lib = explicit_target(
            dir,
            Kind::Lib,
            spec,
            Some((&name, &lib_src)),
            edition,
            features,
        )?;
        units.insert((lib.kind, lib.name.clone()), lib);
    } else if package.autolib != Some(false) && !is_absent(&lib_src)? {
        let lib = Unit {
            kind: Kind::Lib,
            name: package.name.replace('-', "_"),
            src: lib_src,
            edition: edition.into(),
            required_features: Vec::new(),
        };
        units.insert((lib.kind, lib.name.clone()), lib);
    }
    for (kind, specs, auto, auto_dir) in [
        (
            Kind::Bin,
            &member.bin,
            package.autobins != Some(false),
            "src/bin",
        ),
        (
            Kind::Example,
            &member.example,
            package.autoexamples != Some(false),
            "examples",
        ),
    ] {
        let mut inferred = BTreeMap::new();
        // Explicit targets may use Cargo's ordinary inferred path/name.
        if auto
            || specs
                .iter()
                .any(|spec| spec.path.is_none() || spec.name.is_none())
        {
            if kind == Kind::Bin && !is_absent(&dir.join(super::BIN))? {
                inferred.insert(package.name.clone(), dir.join(super::BIN));
            }
            read_auto_targets(&dir.join(auto_dir), &mut inferred)?;
        }
        let mut explicit_paths = BTreeSet::new();
        for spec in specs {
            let fallback = spec
                .name
                .as_ref()
                .and_then(|name| inferred.get_key_value(name))
                .map(|(name, path)| (name.as_str(), path.as_path()));
            let unit = explicit_target(dir, kind, spec, fallback, edition, features)?;
            if !explicit_paths.insert(unit.src.clone())
                || units.insert((kind, unit.name.clone()), unit).is_some()
            {
                return None;
            }
        }
        if auto {
            for (name, src) in inferred {
                if !explicit_paths.contains(&src) && !units.contains_key(&(kind, name.clone())) {
                    units.insert(
                        (kind, name.clone()),
                        Unit {
                            kind,
                            name,
                            src,
                            edition: edition.into(),
                            required_features: Vec::new(),
                        },
                    );
                }
            }
        }
    }
    (units.len() <= MAX_TARGETS).then(|| units.into_values().collect())
}

fn explicit_target(
    dir: &Path,
    kind: Kind,
    spec: &Target,
    fallback: Option<(&str, &Path)>,
    edition: &str,
    features: &BTreeMap<String, Vec<String>>,
) -> Option<Unit> {
    if (kind == Kind::Lib && !spec.required_features.is_empty())
        || spec.proc_macro
        || spec
            .crate_type
            .as_ref()
            .is_some_and(|types| types != &[kind.crate_type()])
        || !spec
            .required_features
            .iter()
            .all(|feature| features.contains_key(feature))
    {
        return None;
    }
    let name = spec.name.as_deref().or(fallback.map(|(name, _)| name))?;
    let edition = spec.edition.as_deref().unwrap_or(edition);
    if !plain_name(name) || !valid_edition(edition) {
        return None;
    }
    let src = match &spec.path {
        Some(path) => join_local(dir, path)?,
        None => fallback?.1.to_path_buf(),
    };
    if !within(dir, &src) || src.extension().is_none_or(|extension| extension != "rs") {
        return None;
    }
    Some(Unit {
        kind,
        name: name.into(),
        src,
        edition: edition.into(),
        required_features: spec.required_features.clone(),
    })
}

fn read_auto_targets(dir: &Path, targets: &mut BTreeMap<String, PathBuf>) -> Option<()> {
    if is_absent(dir)? {
        return Some(());
    }
    ordinary(dir, true)?;
    for path in bounded_entries(dir)? {
        let file = path.file_name()?.to_str()?;
        let (name, src) = if let Some(name) = file.strip_suffix(".rs") {
            (name, path.clone())
        } else if std::fs::symlink_metadata(&path).ok()?.is_dir()
            && !is_absent(&path.join("main.rs"))?
        {
            (file, path.join("main.rs"))
        } else {
            continue;
        };
        if !plain_name(name) || targets.insert(name.into(), src).is_some() {
            return None;
        }
    }
    Some(())
}

fn visit_modules(
    root: &Path,
    src: &Path,
    module_dir: &Path,
    files: &mut Inputs,
    rust_inputs: &mut BTreeSet<String>,
    deadline: Instant,
    visited: &mut BTreeSet<(PathBuf, PathBuf)>,
    unavailable_externs: &BTreeSet<String>,
) -> Option<()> {
    if visited.len() >= MAX_INPUTS || !visited.insert((src.to_path_buf(), module_dir.to_path_buf()))
    {
        return None;
    }
    let code = std::str::from_utf8(files.read(root, src, MAX_SOURCE)?).ok()?;
    let modules = super::workspace_modules(code, deadline, unavailable_externs)?;
    rust_inputs.insert(relative(root, src)?);
    for chain in modules {
        let next_dir = chain
            .iter()
            .fold(module_dir.to_path_buf(), |base, name| base.join(name));
        let flat = next_dir.with_extension("rs");
        let nested = next_dir.join("mod.rs");
        let src = match (is_absent(&flat)?, is_absent(&nested)?) {
            (false, true) => flat,
            (true, false) => nested,
            _ => return None,
        };
        visit_modules(
            root,
            &src,
            &next_dir,
            files,
            rust_inputs,
            deadline,
            visited,
            unavailable_externs,
        )?;
    }
    Some(())
}
