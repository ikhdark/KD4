//! Owns the whole local scope of a `cargo -p` command, for callers that need all of it or none.
//!
//! `None` means unknown. A caller keeps evidence for edits outside a known
//! scope, so whatever this cannot prove is unknown, never left out.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use codex_shell_command::validation::cargo_option;

use super::configuration::ConfigInputs;
use super::configuration::ConfigReadBudget;
use super::configuration::ConfigWalk;
use super::configuration::cargo_home;
use super::configuration::cargo_manifest;
use super::configuration::config_directories;
use super::configuration::config_exists;
use super::configuration::read_discovered_config;
use super::configuration::read_toml_with_limits;
use super::configuration::workspace_paths;
use super::configuration::workspace_root;
use super::package_graph::GRAPH_MAX_BYTES;
use super::package_graph::GRAPH_MAX_FILES;
use super::package_graph::PathBudget;
use super::package_graph::WorkspaceManifest;
use super::package_graph::find_workspace_member;
use super::package_graph::package_name;

pub struct CargoPackageScope {
    /// Manifests, configuration and toolchain files, also those that do not
    /// exist yet: creating one changes the build.
    pub files: BTreeSet<PathBuf>,
    /// The selected packages and every local package they can reach.
    pub directories: BTreeSet<PathBuf>,
}

/// `args` are the arguments after `cargo`, run in `cwd` with the environment of
/// this process.
pub fn cargo_package_scope(args: &[String], cwd: &Path) -> Option<CargoPackageScope> {
    let selected = selected_packages(args)?;
    let mut manifests = Manifests::default();
    let root = declared_workspace(cwd, &mut manifests)?;
    let graph = PackageGraph::read(&root, &mut manifests)?;
    let mut directories = BTreeSet::new();
    let mut pending = selected
        .iter()
        .map(|package| graph.names.get(*package).cloned())
        .collect::<Option<Vec<_>>>()?;
    while let Some(directory) = pending.pop() {
        // A dependency without a readable manifest leaves the scope open.
        let dependencies = graph.dependencies.get(&directory)?;
        if directories.insert(directory) {
            pending.extend(dependencies.iter().cloned());
        }
    }
    let mut files = configuration_files(cwd)?;
    files.extend([root.join("Cargo.toml"), root.join("Cargo.lock")]);
    for directory in cwd.ancestors() {
        files.extend(["rust-toolchain", "rust-toolchain.toml"].map(|name| directory.join(name)));
    }
    Some(CargoPackageScope { files, directories })
}

/// The packages named by `-p`. Unknown without one, because a workspace can
/// reach packages outside `cwd`, and unknown for an option that moves the run,
/// widens it or changes its configuration.
fn selected_packages(args: &[String]) -> Option<BTreeSet<&str>> {
    let end = args.iter().position(|arg| arg == "--").unwrap_or(args.len());
    let options = || args[..end].iter().map(|arg| cargo_option(arg));
    if options().any(|(key, _)| {
        matches!(
            key,
            "-C" | "--manifest-path" | "--workspace" | "--all" | "--exclude" | "--config"
        )
    }) {
        return None;
    }
    let mut packages = BTreeSet::new();
    let mut index = 0;
    while index < end {
        if let ("-p" | "--package", inline) = cargo_option(&args[index]) {
            packages.insert(match inline {
                Some(package) => package,
                None => {
                    index += 1;
                    args[..end].get(index)?
                }
            });
        }
        index += 1;
    }
    (!packages.is_empty()).then_some(packages)
}

/// Parsed manifests of one resolution, each read once.
#[derive(Default)]
struct Manifests {
    budget: ConfigReadBudget,
    parsed: HashMap<PathBuf, Arc<toml::Value>>,
}

impl Manifests {
    fn read(&mut self, path: &Path) -> Result<Arc<toml::Value>, String> {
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
    fn read_in(&mut self, directory: &Path) -> Option<Option<Arc<toml::Value>>> {
        let path = directory.join("Cargo.toml");
        if !config_exists(&path).ok()? {
            return Some(None);
        }
        self.read(&path).ok().map(Some)
    }
}

/// The nearest workspace above `cwd`, or the package in `cwd` itself, provided
/// that Cargo would use the same root.
fn declared_workspace(cwd: &Path, manifests: &mut Manifests) -> Option<PathBuf> {
    let mut declared = None;
    for directory in cwd.ancestors() {
        if let Some(doc) = manifests.read_in(directory)?
            && doc.get("workspace").is_some()
        {
            declared = Some(directory);
            break;
        }
    }
    let declared = match declared {
        Some(directory) => directory,
        None => manifests.read_in(cwd)?.map(|_| cwd)?,
    };
    let manifest = cargo_manifest(cwd, None)?;
    let resolved = workspace_root(cwd, Some(&manifest), &mut |path| manifests.read(path)).ok()?;
    (dunce::canonicalize(&resolved).ok()? == dunce::canonicalize(declared).ok()?)
        .then(|| declared.to_path_buf())
}

/// Every package that the workspace can reach through members and local paths.
#[derive(Default)]
struct PackageGraph {
    names: BTreeMap<String, PathBuf>,
    /// Local dependencies by package directory.
    dependencies: BTreeMap<PathBuf, Vec<PathBuf>>,
}

impl PackageGraph {
    fn read(root: &Path, manifests: &mut Manifests) -> Option<Self> {
        let root = dunce::canonicalize(root).ok()?;
        let root_doc = manifests.read_in(&root)??;
        if has_local_source_overrides(&root_doc) {
            return None;
        }
        let workspace = WorkspaceManifest { root: &root, doc: &root_doc };
        let mut paths = PathBudget::default();
        // Holds resolved directories only, so that each path is resolved once.
        let mut pending = vec![root.clone()];
        if let Some(table) = root_doc.get("workspace") {
            for member in workspace_paths(table, "members")? {
                find_workspace_member(
                    &root,
                    member,
                    &mut |path| paths.charge(path),
                    &mut |manifest| {
                        pending.extend(manifest.parent().map(package_directory));
                        false
                    },
                )?;
            }
        }
        if let Some(dependencies) = workspace.dependencies().and_then(toml::Value::as_table) {
            pending.extend(dependencies.values().filter_map(|dependency| {
                Some(package_directory(&root.join(dependency.get("path")?.as_str()?)))
            }));
        }
        let mut graph = Self::default();
        while let Some(directory) = pending.pop() {
            paths.charge(&directory)?;
            if graph.dependencies.contains_key(&directory) {
                continue;
            }
            let Some(doc) = manifests.read_in(&directory)? else {
                continue;
            };
            // Two packages of one name cannot establish which one is meant.
            if let Some(name) = package_name(&doc)
                && graph.names.insert(name.to_string(), directory.clone()).is_some()
            {
                return None;
            }
            let dependencies = workspace
                .local_dependencies(&doc, &directory, /*include_dev*/ true)?
                .iter()
                .map(|path| package_directory(path))
                .collect::<Vec<_>>();
            pending.extend(
                dependencies
                    .iter()
                    .filter(|path| !graph.dependencies.contains_key(*path))
                    .cloned(),
            );
            graph.dependencies.insert(directory, dependencies);
        }
        Some(graph)
    }
}

fn package_directory(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Every place where Cargo looks for configuration when started in `cwd`.
fn configuration_files(cwd: &Path) -> Option<BTreeSet<PathBuf>> {
    let mut environment = HashMap::new();
    for name in ["CARGO_HOME", "USERPROFILE"] {
        if let Some(value) = std::env::var_os(name) {
            environment.insert(name.to_string(), value.into_string().ok()?);
        }
    }
    let home = cargo_home(cwd, &environment)?;
    let mut reads = ConfigReadBudget {
        inputs: Some(ConfigInputs::default()),
        ..Default::default()
    };
    let mut walk = ConfigWalk::default();
    for directory in config_directories(cwd, Some(&home)) {
        read_discovered_config(&directory, &mut reads, &mut walk).ok()?;
    }
    if reads.documents.values().any(|(config, _)| has_local_source_overrides(config)) {
        return None;
    }
    let mut files = reads.inputs?.paths;
    for path in &files {
        // Cargo passes over a config.toml beside a legacy config file. Its
        // content was not checked either.
        if config_exists(path).ok()?
            && !reads.documents.contains_key(&dunce::canonicalize(path).ok()?)
        {
            return None;
        }
    }
    files.extend(["config", "config.toml"].map(|name| home.join(name)));
    Some(files)
}

/// A declaration is not Cargo's resolved graph. Local replacements can add
/// external inputs even when the selected package declares a registry source.
fn has_local_source_overrides(value: &toml::Value) -> bool {
    let tables = |key: &str| {
        value
            .get(key)
            .and_then(toml::Value::as_table)
            .into_iter()
            .flat_map(|table| table.values())
    };
    value
        .get("paths")
        .is_some_and(|paths| paths.as_array().is_none_or(|paths| !paths.is_empty()))
        || tables("source").any(|source| {
            source.get("directory").is_some() || source.get("local-registry").is_some()
        })
        || tables("patch")
            .filter_map(toml::Value::as_table)
            .flat_map(|dependencies| dependencies.values())
            .chain(tables("replace"))
            .any(|dependency| dependency.get("path").is_some())
}