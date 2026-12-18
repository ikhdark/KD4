//! Resolve Cargo package, manifest and configuration dependencies for an admitted call.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use super::SourceDependencyV1;

pub(super) fn cargo_test_dependencies(
    arguments: &serde_json::Value,
    cwd: &Path,
) -> BTreeSet<SourceDependencyV1> {
    if arguments
        .get("cargo_args")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|args| {
            args.iter()
                .filter_map(serde_json::Value::as_str)
                .take_while(|arg| *arg != "--")
                .any(|arg| arg == "--config" || arg.starts_with("--config="))
        })
    {
        // CLI configuration may replace sources outside the discovered graph.
        return BTreeSet::new();
    }
    let package = arguments
        .get("package")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .or_else(|| cargo_test_package_from_args(arguments));
    cargo_package_dependencies(package.as_deref(), cwd)
}

fn cargo_package_dependencies<'a>(
    packages: impl IntoIterator<Item = &'a str>,
    cwd: &Path,
) -> BTreeSet<SourceDependencyV1> {
    let mut packages = packages.into_iter().peekable();
    if packages.peek().is_none() {
        // A workspace-wide run can include path dependencies outside cwd.
        // Without a selected package graph, its source scope is unknown.
        return BTreeSet::new();
    };
    let workspace = match cargo_workspace_root(cwd) {
        Ok(Some(workspace)) => workspace,
        Ok(None) => {
            let Ok(manifest) = std::fs::read_to_string(cwd.join("Cargo.toml")) else {
                return BTreeSet::new();
            };
            CargoWorkspaceRoot {
                path: cwd.to_path_buf(),
                manifest: Some(CargoManifestRecord::new(manifest)),
            }
        }
        Err(_) => return BTreeSet::new(),
    };
    let workspace_graph =
        cargo_workspace_graph_with_root_manifest(&workspace.path, workspace.manifest);
    if !workspace_graph.complete {
        // A partial graph cannot prove that an external edit is disjoint.
        return BTreeSet::new();
    }
    let Some(package_roots) = packages
        .map(|package| workspace_graph.packages.get(package))
        .collect::<Option<Vec<_>>>()
    else {
        return BTreeSet::new();
    };
    let mut dependencies = BTreeSet::from([
        SourceDependencyV1::new(&workspace.path.join("Cargo.toml"), false),
        SourceDependencyV1::new(&workspace.path.join("Cargo.lock"), false),
    ]);
    // Cargo also loads configuration from its home, which need not be an
    // ancestor of cwd. Relative CARGO_HOME values are relative to the invocation.
    let cargo_home = std::env::var_os("CARGO_HOME")
        .filter(|value| !value.is_empty())
        .map(|path| cwd.join(path))
        .or_else(|| std::env::home_dir().map(|home| home.join(".cargo")));
    let Some(config_dependencies) = cargo_configuration_dependencies(cwd, cargo_home.as_deref())
    else {
        return BTreeSet::new();
    };
    dependencies.extend(config_dependencies);
    // Track absent rustup files too, so creating one invalidates old proof.
    for directory in cwd.ancestors() {
        for input in ["rust-toolchain", "rust-toolchain.toml"] {
            dependencies.insert(SourceDependencyV1::new(&directory.join(input), false));
        }
    }
    let mut visited = BTreeSet::new();
    for package_root in package_roots {
        if !collect_cargo_package_dependencies(
            package_root,
            &workspace_graph,
            &mut visited,
            &mut dependencies,
        ) {
            // A partial graph cannot prove that an external edit is disjoint.
            // Empty dependencies use the existing unknown-scope invalidation path.
            return BTreeSet::new();
        }
    }
    dependencies
}

fn cargo_configuration_dependencies(
    cwd: &Path,
    cargo_home: Option<&Path>,
) -> Option<BTreeSet<SourceDependencyV1>> {
    let cargo_home = cargo_home?;
    let directories = cwd
        .ancestors()
        .map(|directory| directory.join(".cargo"))
        .chain([cargo_home.to_path_buf()])
        .collect::<BTreeSet<_>>();
    let mut dependencies = BTreeSet::new();
    for directory in directories {
        for input in ["config", "config.toml"] {
            let path = directory.join(input);
            dependencies.insert(SourceDependencyV1::new(&path, false));
            match std::fs::read_to_string(&path) {
                Ok(source) => {
                    let config = toml::from_str::<toml::Value>(&source).ok()?;
                    if cargo_has_local_source_overrides(&config) {
                        return None;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
    }
    Some(dependencies)
}

/// A declaration is not Cargo's resolved graph. Local replacements can add
/// external inputs even when the selected package declares a registry source.
fn cargo_has_local_source_overrides(value: &toml::Value) -> bool {
    value
        .get("paths")
        .is_some_and(|paths| paths.as_array().is_none_or(|paths| !paths.is_empty()))
        || value
            .get("source")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flat_map(|sources| sources.values())
            .any(|source| {
                source.get("directory").is_some() || source.get("local-registry").is_some()
            })
        || value
            .get("patch")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flat_map(|sources| sources.values())
            .filter_map(toml::Value::as_table)
            .flat_map(|dependencies| dependencies.values())
            .any(|dependency| dependency.get("path").is_some())
        || value
            .get("replace")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flat_map(|dependencies| dependencies.values())
            .any(|dependency| dependency.get("path").is_some())
}

fn cargo_test_package_from_args(arguments: &serde_json::Value) -> Option<String> {
    let args = arguments.get("cargo_args")?.as_array()?;
    let args = args
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect::<Vec<_>>();
    args.windows(2)
        .find(|pair| matches!(pair[0], "-p" | "--package"))
        .map(|pair| pair[1].to_string())
        .or_else(|| {
            args.iter()
                .find_map(|arg| arg.strip_prefix("--package=").map(str::to_string))
        })
}

struct CargoWorkspaceRoot {
    path: PathBuf,
    manifest: Option<CargoManifestRecord>,
}

fn cargo_workspace_root(cwd: &Path) -> std::io::Result<Option<CargoWorkspaceRoot>> {
    for root in cwd.ancestors() {
        let manifest = match std::fs::read_to_string(root.join("Cargo.toml")) {
            Ok(manifest) => CargoManifestRecord::new(manifest),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if manifest
            .parsed
            .as_ref()
            .is_some_and(|parsed| parsed.get("workspace").is_some())
        {
            return Ok(Some(CargoWorkspaceRoot {
                path: root.to_path_buf(),
                manifest: Some(manifest),
            }));
        }
    }
    Ok(None)
}

#[derive(Clone, Debug)]
struct CargoManifestRecord {
    source: String,
    parsed: Option<toml::Value>,
}

impl CargoManifestRecord {
    fn new(source: String) -> Self {
        let parsed = toml::from_str::<toml::Value>(&source).ok();
        Self { source, parsed }
    }
}

#[derive(Debug, Default)]
struct CargoWorkspaceGraph {
    workspace_root: PathBuf,
    complete: bool,
    packages: BTreeMap<String, PathBuf>,
    manifests: BTreeMap<PathBuf, CargoManifestRecord>,
}

fn cargo_workspace_graph_with_root_manifest(
    workspace_root: &Path,
    root_manifest: Option<CargoManifestRecord>,
) -> CargoWorkspaceGraph {
    cargo_workspace_graph_with_manifest_reader(workspace_root, root_manifest, |path| {
        std::fs::read_to_string(path).ok()
    })
}

fn cargo_workspace_graph_with_manifest_reader(
    workspace_root: &Path,
    root_manifest: Option<CargoManifestRecord>,
    mut read_manifest: impl FnMut(&Path) -> Option<String>,
) -> CargoWorkspaceGraph {
    let workspace_root =
        dunce::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let mut manifest_cache = BTreeMap::new();
    manifest_cache.insert(workspace_root.join("Cargo.toml"), root_manifest);
    cargo_workspace_graph_with_manifest_cache(
        &workspace_root,
        &mut manifest_cache,
        &mut read_manifest,
    )
}

fn cargo_workspace_graph_with_manifest_cache(
    workspace_root: &Path,
    manifest_cache: &mut BTreeMap<PathBuf, Option<CargoManifestRecord>>,
    read_manifest: &mut impl FnMut(&Path) -> Option<String>,
) -> CargoWorkspaceGraph {
    let workspace_root =
        dunce::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let mut graph = CargoWorkspaceGraph {
        workspace_root: workspace_root.clone(),
        complete: true,
        ..Default::default()
    };
    let mut pending = vec![workspace_root.to_path_buf()];
    let root_manifest = cached_cargo_manifest(
        &workspace_root.join("Cargo.toml"),
        manifest_cache,
        read_manifest,
    );
    let root_parsed = root_manifest
        .as_ref()
        .and_then(|manifest| manifest.parsed.as_ref());
    graph.complete = root_parsed.is_some_and(|root| !cargo_has_local_source_overrides(root));
    if !graph.complete {
        return graph;
    }
    if let Some(workspace) = root_parsed.and_then(|parsed| parsed.get("workspace")) {
        if let Some(members) = workspace.get("members").and_then(toml::Value::as_array) {
            for member in members {
                let Some(member) = member.as_str() else {
                    graph.complete = false;
                    return graph;
                };
                let pattern = format!(
                    "{}/{}",
                    glob::Pattern::escape(&workspace_root.to_string_lossy().replace('\\', "/")),
                    member
                );
                match glob::glob(&pattern) {
                    Ok(paths) => {
                        for path in paths {
                            match path {
                                Ok(path) => pending.push(path),
                                Err(_) => {
                                    graph.complete = false;
                                    return graph;
                                }
                            }
                        }
                    }
                    Err(_) => {
                        graph.complete = false;
                        return graph;
                    }
                }
            }
        }
        if let Some(dependencies) = workspace
            .get("dependencies")
            .and_then(toml::Value::as_table)
        {
            pending.extend(dependencies.values().filter_map(|specification| {
                specification
                    .get("path")?
                    .as_str()
                    .map(|path| workspace_root.join(path))
            }));
        }
    }
    let mut visited = BTreeSet::new();
    while let Some(directory) = pending.pop() {
        let directory = dunce::canonicalize(&directory).unwrap_or_else(|_| directory.to_path_buf());
        if !visited.insert(directory.clone()) {
            continue;
        }
        let manifest_path = directory.join("Cargo.toml");
        let manifest = cached_cargo_manifest(&manifest_path, manifest_cache, read_manifest);
        if let Some(manifest) = manifest {
            pending.extend(cargo_manifest_path_dependencies(&manifest, &directory));
            if let Some(name) = cargo_manifest_package_name(&manifest)
                && graph.packages.insert(name, directory.clone()).is_some()
            {
                // Distinct manifests cannot establish one unambiguous package identity.
                graph.complete = false;
                return graph;
            }
            graph.manifests.insert(directory.clone(), manifest);
        }
    }
    graph
}

fn cached_cargo_manifest(
    path: &Path,
    cache: &mut BTreeMap<PathBuf, Option<CargoManifestRecord>>,
    read_manifest: &mut impl FnMut(&Path) -> Option<String>,
) -> Option<CargoManifestRecord> {
    if let Some(manifest) = cache.get(path) {
        return manifest.clone();
    }
    let manifest = read_manifest(path).map(CargoManifestRecord::new);
    cache.insert(path.to_path_buf(), manifest.clone());
    manifest
}

fn cargo_manifest_path_dependencies(
    manifest: &CargoManifestRecord,
    package_root: &Path,
) -> BTreeSet<PathBuf> {
    let Some(parsed) = manifest.parsed.as_ref() else {
        return cargo_manifest_dependency_fallback(&manifest.source, package_root);
    };
    let tables = ["dependencies", "dev-dependencies", "build-dependencies"]
        .into_iter()
        .filter_map(|key| parsed.get(key).and_then(toml::Value::as_table));
    let target_tables = parsed
        .get("target")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(|targets| targets.values())
        .filter_map(toml::Value::as_table)
        .flat_map(|target| {
            ["dependencies", "dev-dependencies", "build-dependencies"]
                .into_iter()
                .filter_map(move |key| target.get(key).and_then(toml::Value::as_table))
        });
    tables
        .chain(target_tables)
        .flat_map(|table| table.values())
        .filter_map(toml::Value::as_table)
        .filter_map(|specification| specification.get("path"))
        .filter_map(toml::Value::as_str)
        .map(|path| package_root.join(path))
        .collect()
}

fn cargo_manifest_package_name(manifest: &CargoManifestRecord) -> Option<String> {
    if let Some(name) = manifest.parsed.as_ref().and_then(|parsed| {
        parsed
            .get("package")?
            .get("name")?
            .as_str()
            .map(str::to_string)
    }) {
        return Some(name);
    }

    // Keep dependency tracking fail-safe when a future Cargo syntax is newer
    // than the bundled TOML parser. Package names are simple quoted scalars,
    // so this narrow fallback can still identify local workspace members.
    let mut in_package = false;
    for raw_line in manifest.source.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if !in_package {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "name" {
            continue;
        }
        let value = value.trim();
        return value
            .strip_prefix('"')
            .and_then(|value| value.split_once('"').map(|(name, _)| name.to_string()))
            .or_else(|| {
                value
                    .strip_prefix('\'')
                    .and_then(|value| value.split_once('\'').map(|(name, _)| name.to_string()))
            });
    }
    None
}

fn collect_cargo_package_dependencies(
    package_root: &Path,
    workspace_graph: &CargoWorkspaceGraph,
    visited: &mut BTreeSet<PathBuf>,
    dependencies: &mut BTreeSet<SourceDependencyV1>,
) -> bool {
    let package_root =
        dunce::canonicalize(package_root).unwrap_or_else(|_| package_root.to_path_buf());
    if !visited.insert(package_root.clone()) {
        return true;
    }
    dependencies.insert(SourceDependencyV1::new(&package_root, true));
    let manifest = workspace_graph.manifests.get(&package_root);
    let Some(manifest) = manifest else {
        return false;
    };
    if !workspace_graph.complete {
        return false;
    }
    // Textual discovery can identify candidates, but cannot prove the absence
    // of dependencies in a manifest that failed to parse.
    let Some(parsed) = manifest.parsed.as_ref() else {
        return false;
    };
    let mut dependency_tables = ["dependencies", "dev-dependencies", "build-dependencies"]
        .into_iter()
        .filter_map(|key| parsed.get(key).and_then(toml::Value::as_table))
        .collect::<Vec<_>>();
    if let Some(targets) = parsed.get("target").and_then(toml::Value::as_table) {
        for target in targets.values().filter_map(toml::Value::as_table) {
            dependency_tables.extend(
                ["dependencies", "dev-dependencies", "build-dependencies"]
                    .into_iter()
                    .filter_map(|key| target.get(key).and_then(toml::Value::as_table)),
            );
        }
    }
    for table in dependency_tables {
        for (dependency_name, specification) in table {
            let (specification, dependency_root) = if specification
                .get("workspace")
                .and_then(toml::Value::as_bool)
                == Some(true)
            {
                let inherited = workspace_graph
                    .manifests
                    .get(&workspace_graph.workspace_root)
                    .and_then(|manifest| manifest.parsed.as_ref())
                    .and_then(|root| {
                        root.get("workspace")?
                            .get("dependencies")?
                            .get(dependency_name)
                    });
                let Some(inherited) = inherited else {
                    return false;
                };
                (inherited, &workspace_graph.workspace_root)
            } else {
                (specification, &package_root)
            };
            let local_root = specification
                .get("path")
                .and_then(toml::Value::as_str)
                .map(|path| dependency_root.join(path));
            if let Some(local_root) = local_root
                && !collect_cargo_package_dependencies(
                    &local_root,
                    workspace_graph,
                    visited,
                    dependencies,
                )
            {
                return false;
            }
        }
    }
    true
}

fn cargo_manifest_dependency_fallback(
    manifest: &str,
    package_root: &Path,
) -> BTreeSet<PathBuf> {
    let mut in_dependency_table = false;
    let mut roots = BTreeSet::new();
    for raw_line in manifest.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            let section = line.trim_matches(['[', ']']).trim();
            in_dependency_table = matches!(
                section,
                "dependencies" | "dev-dependencies" | "build-dependencies"
            ) || section.ends_with(".dependencies")
                || section.ends_with(".dev-dependencies")
                || section.ends_with(".build-dependencies");
            continue;
        }
        if !in_dependency_table || line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((_, specification)) = line.split_once('=') else {
            continue;
        };
        let local_root = inline_dependency_string(specification, "path")
            .map(|path| package_root.join(path));
        if let Some(local_root) = local_root {
            roots.insert(local_root);
        }
    }
    roots
}

fn inline_dependency_string<'a>(specification: &'a str, key: &str) -> Option<&'a str> {
    specification
        .trim()
        .trim_matches(['{', '}'])
        .split(',')
        .filter_map(|field| field.split_once('='))
        .find_map(|(field_key, value)| {
            (field_key.trim() == key).then(|| value.trim().trim_matches(['\'', '"']))
        })
}

pub(super) fn cargo_argv_dependencies(args: &[String], cwd: &Path) -> BTreeSet<SourceDependencyV1> {
    let end = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    let args = &args[..end];
    // Do not assign the invocation cwd's graph to a relocated Cargo run.
    if args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "-C" | "--manifest-path" | "--workspace" | "--all" | "--exclude" | "--config"
        ) || arg.starts_with("-C")
            || arg.starts_with("--manifest-path=")
            || arg.starts_with("--exclude=")
            || arg.starts_with("--config=")
    }) {
        return BTreeSet::new();
    }
    let mut packages = BTreeSet::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if matches!(arg.as_str(), "-p" | "--package") {
            index += 1;
            let Some(package) = args.get(index) else {
                return BTreeSet::new();
            };
            packages.insert(package.clone());
        } else if let Some(package) = arg
            .strip_prefix("--package=")
            .or_else(|| arg.strip_prefix("-p"))
        {
            packages.insert(package.to_string());
        }
        index += 1;
    }
    cargo_package_dependencies(packages.iter().map(String::as_str), cwd)
}
