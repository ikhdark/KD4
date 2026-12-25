//! Bounded Cargo configuration, workspace and directory resolution for admission and source selection.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::io::Read;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use super::rejected;
use super::target_options::TargetOptions;

const BUILD_DIR_TEMPLATE_UNRESOLVED: &str =
    "Cannot resolve a build.build-dir template; use a literal directory.";
const MEMBERSHIP_UNPROVEN: &str =
    "Cannot prove this package's Cargo workspace membership; use an explicit target directory.";

pub(super) fn env_value<'a>(env: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    env.iter()
        .find(|(name, _)| {
            if cfg!(windows) {
                name.eq_ignore_ascii_case(key)
            } else {
                name.as_str() == key
            }
        })
        .map(|(_, value)| value.as_str())
}

#[derive(Default)]
pub(super) struct CargoDirectories {
    pub(super) target: Option<ConfigDirectory>,
    pub(super) build: Option<ConfigDirectory>,
    pub(super) aliases: HashMap<String, toml::Value>,
}

impl CargoDirectories {
    pub(super) fn merge(&mut self, layer: Self) {
        if layer.target.is_some() {
            self.target = layer.target;
        }
        if layer.build.is_some() {
            self.build = layer.build;
        }
        for (name, value) in layer.aliases {
            match (self.aliases.get_mut(&name), value) {
                (Some(toml::Value::Array(previous)), toml::Value::Array(later)) => {
                    previous.extend(later)
                }
                (_, value) => {
                    self.aliases.insert(name, value);
                }
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct ConfigDirectory {
    pub(super) value: String,
    pub(super) base: PathBuf,
}

impl ConfigDirectory {
    pub(super) fn new(value: &str, base: &Path) -> Self {
        Self {
            value: value.to_string(),
            base: base.to_path_buf(),
        }
    }

    pub(super) fn build_path(
        self,
        workspace: &Path,
        home: Option<&Path>,
    ) -> Result<PathBuf, String> {
        let mut value = self
            .value
            .replace("{workspace-root}", &workspace.to_string_lossy());
        if value.contains("{cargo-cache-home}") {
            let home =
                home.ok_or_else(|| rejected("Cannot resolve Cargo home in build.build-dir."))?;
            value = value.replace("{cargo-cache-home}", &home.to_string_lossy());
        }
        // Do not invent Cargo's workspace-path hash or miss a junction at the
        // real expanded path. A literal override can resolve this uncertainty.
        if value.contains(['{', '}']) {
            return Err(rejected(
                BUILD_DIR_TEMPLATE_UNRESOLVED,
            ));
        }
        Ok(self.base.join(value))
    }
}

/// Where Cargo puts final artifacts and intermediate ones, in that order.
pub(super) fn artifact_directories(
    configured: &CargoDirectories,
    mut walk: ConfigWalk,
    options: &TargetOptions<'_>,
    install_root: Option<&Path>,
    home: Option<&Path>,
    env: &HashMap<String, String>,
    budget: &mut ConfigReadBudget,
) -> Result<(PathBuf, PathBuf), String> {
    let TargetOptions { cwd, target, overrides, manifest, .. } = options;
    let mut configured = CargoDirectories {
        target: configured.target.clone(),
        build: configured.build.clone(),
        ..Default::default()
    };
    for (key, destination) in [
        ("CARGO_BUILD_TARGET_DIR", &mut configured.target),
        ("CARGO_BUILD_BUILD_DIR", &mut configured.build),
    ] {
        if let Some(value) = env_value(env, key) {
            *destination = Some(ConfigDirectory::new(value, cwd));
        }
    }
    for value in overrides {
        configured.merge(read_config_override(value, cwd, budget, &mut walk)?);
    }
    // Independently verified with Cargo 1.98.1 metadata: the dedicated variable
    // beats --config build.target-dir, unlike CARGO_BUILD_TARGET_DIR.
    if let Some(value) = env_value(env, "CARGO_TARGET_DIR") {
        configured.target = Some(ConfigDirectory::new(value, cwd));
    }
    if let Some(value) = target {
        configured.target = Some(ConfigDirectory::new(value, cwd));
    }
    let needs_workspace = configured.target.is_none()
        || configured
            .build
            .as_ref()
            .is_some_and(|value| value.value.contains("{workspace-root}"));
    let workspace = if needs_workspace {
        let manifest = install_root.map(|root| root.join("Cargo.toml"))
            .or_else(|| cargo_manifest(cwd, manifest.as_deref()));
        workspace_root(cwd, manifest.as_deref(), &mut |path| {
            read_admission_toml(path, budget, &mut walk)
        })?
    } else {
        cwd.clone()
    };
    let target = configured
        .target
        .map(|value| value.base.join(value.value))
        .unwrap_or_else(|| workspace.join("target"));
    let build = match configured.build {
        Some(value) => value.build_path(&workspace, home)?,
        None => target.clone(),
    };
    Ok((target, build))
}

pub(super) fn cargo_home(cwd: &Path, env: &HashMap<String, String>) -> Option<PathBuf> {
    env_value(env, "CARGO_HOME")
        .filter(|path| !path.is_empty())
        .map(|path| cwd.join(path))
        .or_else(|| {
            env_value(env, if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .map(|home| Path::new(home).join(".cargo"))
        })
}

pub(super) fn config_directories(cwd: &Path, home: Option<&Path>) -> impl Iterator<Item = PathBuf> {
    let mut ancestors = cwd.ancestors().collect::<Vec<_>>();
    ancestors.reverse();
    // Cargo loads its home last only when no ancestor supplied it.
    let directories = ancestors.into_iter().map(|path| path.join(".cargo")).collect::<Vec<_>>();
    home.filter(|home| {
        let identity = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
        !directories.iter().any(|dir| {
            dir == *home || dir.canonicalize().unwrap_or_else(|_| dir.clone()) == identity
        })
    }).map(Path::to_path_buf)
        .into_iter()
        .chain(directories)
}

#[derive(Default)]
pub(super) struct ConfigReadBudget {
    pub(super) files: usize,
    pub(super) bytes: usize,
    pub(super) inputs: Option<ConfigInputs>,
    pub(super) documents: HashMap<PathBuf, (Arc<toml::Value>, usize)>,
}

pub(super) const CONFIG_MAX_FILES: usize = 64;
pub(super) const CONFIG_MAX_BYTES: usize = 1024 * 1024;
const CONFIG_READ_LIMIT: &str = "Cargo configuration exceeds the bounded admission read.";

// A document can be applied repeatedly (e.g. includes or Cargo home layering).
// Preserve the old per-resolution work bounds even on cache hits, independently
// of the admission-wide budget on physical reads.
#[derive(Clone, Copy, Default)]
pub(super) struct ConfigWalk {
    files: usize,
    bytes: usize,
}

impl ConfigWalk {
    fn check_limit(self) -> Result<(), String> {
        if self.files >= CONFIG_MAX_FILES || self.bytes >= CONFIG_MAX_BYTES {
            return Err(rejected(CONFIG_READ_LIMIT));
        }
        Ok(())
    }

    fn cached_application(&mut self, bytes: usize) -> Result<(), String> {
        self.check_limit()?;
        self.files += 1;
        self.bytes += bytes;
        if self.bytes > CONFIG_MAX_BYTES {
            return Err(rejected(CONFIG_READ_LIMIT));
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct ConfigInputs {
    pub(super) paths: BTreeSet<PathBuf>,
    bytes: usize,
    pub(super) exhausted: bool,
}

impl ConfigReadBudget {
    fn note_config(&mut self, path: &Path) -> Result<(), String> {
        let Some(inputs) = &mut self.inputs else {
            return Ok(());
        };
        if inputs.paths.contains(path) {
            return Ok(());
        }
        let bytes = inputs.bytes.saturating_add(path.as_os_str().len());
        if inputs.paths.len() >= 16_384 || bytes > 16 * 1024 * 1024 {
            inputs.exhausted = true;
            return Err(rejected("Cargo configuration input inventory exceeds its bound."));
        }
        inputs.bytes = bytes;
        inputs.paths.insert(path.to_path_buf());
        Ok(())
    }
}

pub(super) fn read_discovered_config(
    directory: &Path,
    budget: &mut ConfigReadBudget,
    walk: &mut ConfigWalk,
) -> Result<Option<CargoDirectories>, String> {
    let legacy = directory.join("config");
    let modern = directory.join("config.toml");
    // Retain both candidates, even if absent; only the winning file can
    // contribute includes. Cargo prefers the legacy name when both exist.
    budget.note_config(&legacy)?;
    budget.note_config(&modern)?;
    if config_exists(&legacy)? {
        return read_config(&legacy, budget, walk, &mut Vec::new()).map(Some);
    }
    if config_exists(&modern)? {
        return read_config(&modern, budget, walk, &mut Vec::new()).map(Some);
    }
    Ok(None)
}

// Cargo derives config-relative values from the normalized lexical path,
// not a symlink's destination or an uncollapsed parent component.
fn config_path(directory: &Path, value: &str) -> Result<PathBuf, String> {
    codex_utils_absolute_path::AbsolutePathBuf::try_resolve_literal_path_against_base(value, directory)
        .map(|path| path.to_path_buf())
        .map_err(|_| rejected("Cannot resolve Cargo configuration path."))
}

pub(super) fn read_config_override(
    value: &str,
    cwd: &Path,
    budget: &mut ConfigReadBudget,
    walk: &mut ConfigWalk,
) -> Result<CargoDirectories, String> {
    // Cargo checks for a file first, even when its name contains '='.
    if value.contains('=') && !cwd.join(value).exists() {
        let value = toml::from_str::<toml::Value>(value)
            .map_err(|_| rejected("Cannot parse Cargo --config override."))?;
        config_values(&value, cwd, cwd, budget, walk, &mut Vec::new())
    } else {
        read_config(&config_path(cwd, value)?, budget, walk, &mut Vec::new())
    }
}

pub(super) fn config_exists(path: &Path) -> Result<bool, String> {
    match std::fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(rejected("Cannot inspect Cargo configuration.")),
    }
}

pub(super) fn read_admission_toml(
    path: &Path,
    budget: &mut ConfigReadBudget,
    walk: &mut ConfigWalk,
) -> Result<toml::Value, String> {
    walk.check_limit()?;
    let (files, bytes) = (budget.files, budget.bytes);
    let max_bytes = CONFIG_MAX_BYTES.min(bytes + (CONFIG_MAX_BYTES - walk.bytes));
    let result = read_toml_with_limits(path, budget, CONFIG_MAX_FILES, max_bytes);
    walk.files += budget.files - files;
    walk.bytes += budget.bytes - bytes;
    result
}

pub(super) fn read_toml_with_limits(
    path: &Path, budget: &mut ConfigReadBudget, max_files: usize, max_bytes: usize,
) -> Result<toml::Value, String> {
    const MAX_FILE_BYTES: usize = 1024 * 1024;
    const READ_ERROR: &str = "Cannot read Cargo configuration.";
    if budget.files >= max_files || budget.bytes >= max_bytes {
        return Err(rejected(CONFIG_READ_LIMIT));
    }
    budget.files += 1;
    let file = std::fs::File::open(path).map_err(|_| rejected(READ_ERROR))?;
    let mut text = String::new();
    let allowance = (max_bytes - budget.bytes).min(MAX_FILE_BYTES) + 1;
    let mut limited = file.take(allowance as u64);
    let read = limited.read_to_string(&mut text);
    budget.bytes += allowance - limited.limit() as usize;
    read.map_err(|_| rejected(READ_ERROR))?;
    if budget.bytes > max_bytes || text.len() > MAX_FILE_BYTES {
        return Err(rejected(CONFIG_READ_LIMIT));
    }
    // Value::from_str parses a single TOML value, not a Cargo document. Even
    // ordinary [env], [package], and [workspace] tables require from_str.
    toml::from_str(&text).map_err(|_| {
        rejected(&format!(
            "Cannot parse Cargo configuration {} to resolve its directories.",
            path.display()
        ))
    })
}

fn read_config(
    path: &Path,
    budget: &mut ConfigReadBudget,
    walk: &mut ConfigWalk,
    active: &mut Vec<PathBuf>,
) -> Result<CargoDirectories, String> {
    budget.note_config(path)?;
    let identity = dunce::canonicalize(path)
        .map_err(|_| rejected("Cannot read an included Cargo configuration."))?;
    if active.len() >= 16 || active.contains(&identity) {
        return Err(rejected(
            "Cargo configuration include cycle or depth limit.",
        ));
    }
    active.push(identity.clone());
    let result = (|| {
        let config = if let Some((config, bytes)) = budget.documents.get(&identity) {
            walk.cached_application(*bytes)?;
            Arc::clone(config)
        } else {
            let previous = budget.bytes;
            let config = Arc::new(read_admission_toml(path, budget, walk)?);
            budget.documents.insert(identity, (Arc::clone(&config), budget.bytes - previous));
            config
        };
        let directory = path
            .parent()
            .ok_or_else(|| rejected("Cargo config has no parent directory."))?;
        // Includes resolve beside their including file, but directory values
        // use their own file's parent-of-parent. Confirmed by metadata probes.
        config_values(
            &config,
            directory.parent().unwrap_or(directory),
            directory,
            budget,
            walk,
            active,
        )
    })();
    active.pop();
    result
}

fn config_values(
    config: &toml::Value,
    base: &Path,
    include_dir: &Path,
    budget: &mut ConfigReadBudget,
    walk: &mut ConfigWalk,
    active: &mut Vec<PathBuf>,
) -> Result<CargoDirectories, String> {
    let mut result = CargoDirectories::default();
    if let Some(include) = config.get("include") {
        let includes = include
            .as_array()
            .ok_or_else(|| rejected("Cargo include must be an array."))?;
        for item in includes {
            let (path, optional) = if let Some(path) = item.as_str() {
                (path, false)
            } else {
                let path = item
                    .get("path")
                    .and_then(toml::Value::as_str)
                    .ok_or_else(|| rejected("Cargo include is missing its path."))?;
                let optional = item
                    .get("optional")
                    .map(|value| {
                        value
                            .as_bool()
                            .ok_or_else(|| rejected("Cargo include.optional must be boolean."))
                    })
                    .transpose()?
                    .unwrap_or(false);
                (path, optional)
            };
            let path = config_path(include_dir, path)?;
            if optional {
                budget.note_config(&path)?;
                if !config_exists(&path)? {
                    continue;
                }
            }
            result.merge(read_config(&path, budget, walk, active)?);
        }
    }
    // Later includes override earlier includes; the including file wins last.
    if let Some(aliases) = config.get("alias").and_then(toml::Value::as_table) {
        result.merge(CargoDirectories {
            aliases: aliases
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            ..Default::default()
        });
    }
    for (key, destination) in [
        ("target-dir", &mut result.target),
        ("build-dir", &mut result.build),
    ] {
        if let Some(value) = config.get("build").and_then(|build| build.get(key)) {
            let value = value
                .as_str()
                .ok_or_else(|| rejected(&format!("Cargo build.{key} is not a string.")))?;
            *destination = Some(ConfigDirectory::new(value, base));
        }
    }
    Ok(result)
}

pub(super) fn cargo_manifest(cwd: &Path, explicit: Option<&str>) -> Option<PathBuf> {
    explicit.map(|path| cwd.join(path)).or_else(|| {
        cwd.ancestors()
            .map(|directory| directory.join("Cargo.toml"))
            .find(|path| path.is_file())
    })
}

pub(super) fn workspace_paths<'a>(workspace: &'a toml::Value, key: &str) -> Option<Vec<&'a str>> {
    match workspace.get(key) {
        Some(paths) => paths.as_array()?.iter().map(toml::Value::as_str).collect(),
        None => Some(Vec::new()),
    }
}

pub(super) fn workspace_excluded(
    root: &Path,
    manifest: &Path,
    members: &[&str],
    exclusions: &[&str],
) -> bool {
    // Cargo checks literal path prefixes here, not glob patterns. Literal
    // members take precedence even under an excluded parent.
    if exclusions.is_empty() {
        return false;
    }
    let normalized = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path_checked(manifest);
    let manifest = normalized.as_ref().map_or(manifest, |path| path.as_path());
    if manifest.parent() == Some(root) && manifest.ends_with("Cargo.toml") {
        return false;
    }
    let matches = |path: &str| {
        config_path(root, path).is_ok_and(|prefix| manifest.starts_with(prefix))
    };
    exclusions.iter().any(|path| matches(path))
        && !members.iter().any(|path| {
            manifest.starts_with(root.join(path))
                || (!path.contains(['*', '?', '[']) && matches(path))
        })
}

pub(super) fn workspace_root<D: std::borrow::Borrow<toml::Value>>(
    cwd: &Path,
    manifest: Option<&Path>,
    read_manifest: &mut impl FnMut(&Path) -> Result<D, String>,
) -> Result<PathBuf, String> {
    let Some(manifest) = manifest else {
        return Ok(cwd.to_path_buf());
    };
    let package = read_manifest(manifest)?;
    let package = package.borrow();
    let directory = manifest
        .parent()
        .ok_or_else(|| rejected("Cargo manifest has no parent directory."))?;
    if let Some(path) = package.get("package").and_then(|p| p.get("workspace")) {
        return path
            .as_str()
            .map(|path| directory.join(path))
            .ok_or_else(|| rejected("Cargo package.workspace is not a path."));
    }
    if package.get("workspace").is_some() {
        return Ok(directory.to_path_buf());
    }
    for parent in directory.ancestors().skip(1) {
        let manifest = parent.join("Cargo.toml");
        if config_exists(&manifest)?
            && let Some(workspace) = read_manifest(&manifest)?.borrow().get("workspace")
        {
            let parent = resolved(parent)?;
            let directory = resolved(directory)?;
            let relative = directory
                .strip_prefix(&parent)
                .map_err(|_| rejected("Cannot prove Cargo workspace membership."))?;
            let paths = |key| {
                workspace_paths(workspace, key)
                    .ok_or_else(|| rejected("Cargo workspace membership is not a path array."))
            };
            let members = paths("members")?;
            if workspace_excluded(&parent, &directory.join("Cargo.toml"), &members, &paths("exclude")?) {
                return Ok(directory);
            }
            for member in members {
                if !member.contains(['*', '?', '[']) {
                    if config_path(&parent, member)? == directory {
                        return Ok(parent);
                    }
                    continue;
                }
                let pattern = glob::Pattern::new(member)
                    .map_err(|_| rejected("Cannot parse Cargo workspace member pattern."))?;
                if pattern.matches_path_with(
                    relative,
                    glob::MatchOptions {
                        require_literal_separator: true,
                        ..glob::MatchOptions::new()
                    },
                ) {
                    return Ok(parent);
                }
            }
            // Cargo can infer members through path dependencies. Without the
            // dependency graph, an unmatched nested package is not proof that
            // the ancestor owns its default target directory.
            return Err(rejected(MEMBERSHIP_UNPROVEN));
        }
    }
    Ok(directory.to_path_buf())
}

pub(super) fn resolved(path: &Path) -> Result<PathBuf, String> {
    const OWNERSHIP_ERROR: &str = "Cannot establish Cargo directory ownership.";
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|_| rejected("Cannot resolve the current directory."))?
            .join(path)
    };
    // Canonicalize the ORIGINAL existing prefix, before removing any '..'.
    // alias/../absent follows alias first, just as the filesystem does.
    for ancestor in absolute.ancestors() {
        if let Ok(mut base) = dunce::canonicalize(ancestor) {
            let suffix = absolute
                .strip_prefix(ancestor)
                .map_err(|_| rejected("Cannot resolve the Cargo directory suffix."))?;
            for component in suffix.components() {
                match component {
                    // Resolving through an absent component would require
                    // creating it first. Do not guess away a later symlink.
                    Component::ParentDir => {
                        return Err(rejected(
                            "Cannot prove ownership through an absent parent traversal.",
                        ));
                    }
                    Component::CurDir => {}
                    other => base.push(other.as_os_str()),
                }
            }
            return Ok(base);
        }
        // Permission failures/dangling links are not evidence of absence.
        if let Err(error) = std::fs::symlink_metadata(ancestor)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(rejected(OWNERSHIP_ERROR));
        }
        if std::fs::symlink_metadata(ancestor).is_ok() {
            return Err(rejected("Cannot canonicalize an existing Cargo directory."));
        }
    }
    Err(rejected(OWNERSHIP_ERROR))
}

pub(super) fn managed_target(path: &Path) -> Result<Option<PathBuf>, String> {
    let path = resolved(path)?;
    for root in path.ancestors() {
        // The existing lane owner publishes this marker for default and custom
        // roots. Honor it anywhere, independent of checkout, crate or lane name.
        // Presence reserves the tree even if its contents are malformed; only
        // the owning runner may validate or repair its marker.
        if config_exists(&root.join(".codex-cargo-lanes-root"))? {
            return Ok(Some(root.to_path_buf()));
        }
        // Preserve the pre-marker core lane reservation in older checkouts.
        if root.join("codex-rs/.config/kd4-rust-tests.toml").is_file() {
            let lane = resolved(&root.join("codex-rs/target/lanes/core-tests"))?;
            let protected = if cfg!(windows) {
                Path::new(&path.to_string_lossy().to_ascii_lowercase())
                    .starts_with(lane.to_string_lossy().to_ascii_lowercase())
            } else {
                path.starts_with(&lane)
            };
            if protected {
                return Ok(Some(lane));
            }
        }
    }
    Ok(None)
}
