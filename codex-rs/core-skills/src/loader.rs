mod discovery;
mod environment;
mod namespace;

pub use environment::EnvironmentSkillLoadOutcome;
pub use environment::EnvironmentSkillMetadata;
pub use environment::load_environment_skills_from_root;

use crate::model::SkillDependencies;
use crate::model::SkillError;
use crate::model::SkillInterface;
use crate::model::SkillLoadOutcome;
use crate::model::SkillMetadata;
use crate::model::SkillPolicy;
use crate::model::SkillToolDependency;
use crate::system::system_cache_root_dir;
use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStack;
use codex_config::ConfigLayerStackOrdering;
use codex_config::default_project_root_markers;
use codex_config::merge_toml_values;
use codex_config::project_root_markers_from_config;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::FileSystemSandboxContext;
use codex_exec_server::LOCAL_FS;
use codex_plugin::PluginSkillRoot;
use codex_protocol::protocol::Product;
use codex_protocol::protocol::SkillScope;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::AbsolutePathBufGuard;
use codex_utils_path_uri::PathUri;
use dirs::home_dir;
use discovery::DirectorySymlinkPolicy;
use discovery::DiscoveredSkill;
use discovery::HiddenDirectoryPolicy;
use discovery::MAX_CONCURRENT_SKILL_LOADS;
use discovery::SkillDiscovery;
use discovery::SkillDiscoveryOptions;
use discovery::SkillMetadataDiscovery;
use discovery::discover_skills;
use futures::FutureExt;
use futures::StreamExt;
use namespace::SkillNamespaceResolver;
use noyalib::compat::serde_yaml;
use serde::Deserialize;
use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use toml::Value as TomlValue;
use tracing::error;

#[derive(Debug, Deserialize)]
struct SkillFrontmatter {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    metadata: SkillFrontmatterMetadata,
}

#[derive(Debug, Default, Deserialize)]
struct SkillFrontmatterMetadata {
    #[serde(default, rename = "short-description")]
    short_description: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct SkillMetadataFile {
    #[serde(default)]
    interface: Option<serde_yaml::Value>,
    #[serde(default)]
    dependencies: Option<serde_yaml::Value>,
    #[serde(default)]
    policy: Option<Policy>,
}

#[derive(Default)]
struct LoadedSkillMetadata {
    interface: Option<SkillInterface>,
    dependencies: Option<SkillDependencies>,
    policy: Option<SkillPolicy>,
    diagnostics: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Interface {
    display_name: Option<String>,
    short_description: Option<String>,
    icon_small: Option<PathBuf>,
    icon_large: Option<PathBuf>,
    brand_color: Option<String>,
    default_prompt: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Dependencies {
    #[serde(default)]
    tools: Vec<DependencyTool>,
}

#[derive(Debug, Deserialize)]
struct Policy {
    #[serde(default)]
    allow_implicit_invocation: Option<bool>,
    #[serde(default)]
    products: Vec<Product>,
}

#[derive(Debug, Default, Deserialize)]
struct DependencyTool {
    #[serde(rename = "type")]
    kind: Option<String>,
    value: Option<String>,
    description: Option<String>,
    transport: Option<String>,
    command: Option<String>,
    url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSkillFrontmatter {
    name: String,
    description: String,
    short_description: Option<String>,
}

const SKILLS_FILENAME: &str = "SKILL.md";
const AGENTS_DIR_NAME: &str = ".agents";
const SKILLS_METADATA_DIR: &str = "agents";
const SKILLS_METADATA_FILENAME: &str = "openai.yaml";
const SKILLS_DIR_NAME: &str = "skills";
const MAX_NAME_LEN: usize = 64;
const MAX_QUALIFIED_NAME_LEN: usize = 128;
const MAX_DESCRIPTION_LEN: usize = 1024;
const MAX_SHORT_DESCRIPTION_LEN: usize = MAX_DESCRIPTION_LEN;
const MAX_DEFAULT_PROMPT_LEN: usize = MAX_DESCRIPTION_LEN;
const MAX_DEPENDENCY_TYPE_LEN: usize = MAX_NAME_LEN;
const MAX_DEPENDENCY_TRANSPORT_LEN: usize = MAX_NAME_LEN;
const MAX_DEPENDENCY_VALUE_LEN: usize = MAX_DESCRIPTION_LEN;
const MAX_DEPENDENCY_DESCRIPTION_LEN: usize = MAX_DESCRIPTION_LEN;
const MAX_DEPENDENCY_COMMAND_LEN: usize = MAX_DESCRIPTION_LEN;
const MAX_DEPENDENCY_URL_LEN: usize = MAX_DESCRIPTION_LEN;
// Traversal depth from the skills root.
const MAX_SCAN_DEPTH: usize = 6;
const MAX_SKILLS_DIRS_PER_ROOT: usize = 2000;

struct ResolvedDiscoveredSkill {
    skill: DiscoveredSkill,
    path: AbsolutePathBuf,
    path_uri: PathUri,
}

#[derive(Debug)]
enum SkillParseError {
    Read(std::io::Error),
    MissingFrontmatter,
    InvalidYaml(serde_yaml::Error),
    MissingField(&'static str),
    InvalidField { field: &'static str, reason: String },
}

impl fmt::Display for SkillParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SkillParseError::Read(e) => write!(f, "failed to read file: {e}"),
            SkillParseError::MissingFrontmatter => {
                write!(f, "missing YAML frontmatter delimited by ---")
            }
            SkillParseError::InvalidYaml(e) => write!(f, "invalid YAML: {e}"),
            SkillParseError::MissingField(field) => write!(f, "missing field `{field}`"),
            SkillParseError::InvalidField { field, reason } => {
                write!(f, "invalid {field}: {reason}")
            }
        }
    }
}

impl Error for SkillParseError {}

pub struct SkillRoot {
    pub path: AbsolutePathBuf,
    pub scope: SkillScope,
    pub file_system: Arc<dyn ExecutorFileSystem>,
    pub plugin_id: Option<String>,
    pub plugin_namespace: Option<String>,
    pub plugin_root: Option<AbsolutePathBuf>,
}

pub async fn load_skills_from_roots<I>(
    roots: I,
    plugin_skill_snapshots: Option<&crate::PluginSkillSnapshots>,
) -> SkillLoadOutcome
where
    I: IntoIterator<Item = SkillRoot> + Send,
    I::IntoIter: Send,
{
    load_skills_from_roots_with_repository_sandbox(roots, plugin_skill_snapshots, None, None).await
}

/// Like [`load_skills_from_roots`], but discovers and later reads repository-scoped
/// roots under `repository_sandbox`, the turn's current filesystem authority.
pub(crate) async fn load_skills_from_roots_with_repository_sandbox<I>(
    roots: I,
    plugin_skill_snapshots: Option<&crate::PluginSkillSnapshots>,
    repository_sandbox: Option<&FileSystemSandboxContext>,
    root_reuse: Option<&crate::service::RootSnapshotReuse<'_>>,
) -> SkillLoadOutcome
where
    I: IntoIterator<Item = SkillRoot> + Send,
    I::IntoIter: Send,
{
    crate::root_loader::load_and_merge_skill_roots(
        roots,
        plugin_skill_snapshots,
        repository_sandbox,
        root_reuse,
    )
    .boxed()
    .await
}

#[derive(Clone)]
pub(crate) struct SkillRootSnapshot {
    pub(crate) root: AbsolutePathBuf,
    pub(crate) skills: Vec<SkillMetadata>,
    pub(crate) errors: Vec<SkillError>,
    pub(crate) has_retryable_read_failures: bool,
    pub(crate) discovery_dependencies: HashSet<AbsolutePathBuf>,
    pub(crate) file_system: Arc<dyn ExecutorFileSystem>,
}

pub(crate) async fn load_skill_root(
    root: SkillRoot,
    repository_sandbox: Option<&FileSystemSandboxContext>,
) -> SkillRootSnapshot {
    let SkillRoot {
        path,
        scope,
        file_system,
        plugin_id,
        plugin_namespace,
        plugin_root,
    } = root;
    // Only repository roots follow the turn's authority; host-owned roots keep theirs.
    let sandbox = repository_sandbox.filter(|_| scope == SkillScope::Repo);
    let mut outcome = SkillLoadOutcome::default();
    let root = canonicalize_for_skill_identity(file_system.as_ref(), &path, sandbox, &mut outcome).await;
    load_skills_under_root(
        file_system.as_ref(),
        &root,
        scope,
        plugin_id.as_deref(),
        plugin_namespace.as_deref(),
        plugin_root.as_ref(),
        sandbox,
        &mut outcome,
    )
    .await;
    if path != root {
        for skill in &mut outcome.skills {
            let logical_paths = skill
                .discovery_paths
                .iter()
                .chain(std::iter::once(&skill.path_to_skills_md))
                .filter_map(|discovered| {
                    discovered
                        .as_path()
                        .strip_prefix(root.as_path())
                        .ok()
                        .map(|relative| path.join(relative))
                })
                .collect::<Vec<_>>();
            skill.discovery_paths.extend(logical_paths);
        }
    }
    if !file_system.uses_host_native_paths() {
        for skill in &mut outcome.skills {
            skill.source = Some(crate::model::SkillSource {
                root: root.clone(),
                file_system: crate::service::FileSystemIdentity(Arc::clone(&file_system)),
            });
        }
    }
    SkillRootSnapshot {
        root,
        skills: outcome.skills,
        errors: outcome.errors,
        has_retryable_read_failures: outcome.has_retryable_read_failures,
        discovery_dependencies: outcome.discovery_dependencies,
        file_system,
    }
}

pub(crate) async fn skill_roots(
    fs: Option<Arc<dyn ExecutorFileSystem>>,
    config_layer_stack: &ConfigLayerStack,
    cwd: &AbsolutePathBuf,
    plugin_skill_roots: Vec<PluginSkillRoot>,
    extra_skill_roots: Vec<AbsolutePathBuf>,
    repository_sandbox: Option<&FileSystemSandboxContext>,
) -> (Vec<SkillRoot>, Vec<SkillError>) {
    let home_dir =
        home_dir().and_then(|path| AbsolutePathBuf::from_absolute_path_checked(path).ok());
    skill_roots_with_home_dir(
        fs,
        config_layer_stack,
        cwd,
        home_dir.as_ref(),
        plugin_skill_roots,
        extra_skill_roots,
        repository_sandbox,
    )
    .await
}

async fn skill_roots_with_home_dir(
    fs: Option<Arc<dyn ExecutorFileSystem>>,
    config_layer_stack: &ConfigLayerStack,
    cwd: &AbsolutePathBuf,
    home_dir: Option<&AbsolutePathBuf>,
    plugin_skill_roots: Vec<PluginSkillRoot>,
    extra_skill_roots: Vec<AbsolutePathBuf>,
    repository_sandbox: Option<&FileSystemSandboxContext>,
) -> (Vec<SkillRoot>, Vec<SkillError>) {
    let mut roots = skill_roots_from_layer_stack_inner(config_layer_stack, home_dir, fs.clone());
    roots.extend(plugin_skill_roots.into_iter().map(|root| SkillRoot {
        path: root.path,
        scope: SkillScope::User,
        file_system: Arc::clone(&LOCAL_FS),
        plugin_id: Some(root.plugin_id),
        plugin_namespace: Some(root.plugin_namespace),
        plugin_root: Some(root.plugin_root),
    }));
    roots.extend(extra_skill_roots.into_iter().map(|path| SkillRoot {
        path,
        scope: SkillScope::User,
        file_system: Arc::clone(&LOCAL_FS),
        plugin_id: None,
        plugin_namespace: None,
        plugin_root: None,
    }));
    let (repo_roots, errors) = repo_agents_skill_roots(fs, config_layer_stack, cwd, repository_sandbox).await;
    roots.extend(repo_roots);
    dedupe_skill_roots_by_path(&mut roots);
    (roots, errors)
}

fn skill_roots_from_layer_stack_inner(
    config_layer_stack: &ConfigLayerStack,
    home_dir: Option<&AbsolutePathBuf>,
    repo_fs: Option<Arc<dyn ExecutorFileSystem>>,
) -> Vec<SkillRoot> {
    let mut roots = Vec::new();

    for layer in config_layer_stack.get_layers(
        ConfigLayerStackOrdering::HighestPrecedenceFirst,
        /*include_disabled*/ true,
    ) {
        let Some(config_folder) = layer.config_folder() else {
            continue;
        };

        match &layer.name {
            ConfigLayerSource::Project { .. } => {
                if let Some(repo_fs) = &repo_fs {
                    roots.push(SkillRoot {
                        path: config_folder.join(SKILLS_DIR_NAME),
                        scope: SkillScope::Repo,
                        file_system: Arc::clone(repo_fs),
                        plugin_id: None,
                        plugin_namespace: None,
                        plugin_root: None,
                    });
                }
            }
            ConfigLayerSource::User { .. } => {
                // Deprecated user skills location (`$CODEX_HOME/skills`), kept for backward
                // compatibility.
                roots.push(SkillRoot {
                    path: config_folder.join(SKILLS_DIR_NAME),
                    scope: SkillScope::User,
                    file_system: Arc::clone(&LOCAL_FS),
                    plugin_id: None,
                    plugin_namespace: None,
                    plugin_root: None,
                });

                // `$HOME/.agents/skills` (user-installed skills).
                if let Some(home_dir) = home_dir {
                    roots.push(SkillRoot {
                        path: home_dir.join(AGENTS_DIR_NAME).join(SKILLS_DIR_NAME),
                        scope: SkillScope::User,
                        file_system: Arc::clone(&LOCAL_FS),
                        plugin_id: None,
                        plugin_namespace: None,
                        plugin_root: None,
                    });
                }

                // Embedded system skills are cached under `$CODEX_HOME/skills/.system` and are a
                // special case (not a config layer).
                roots.push(SkillRoot {
                    path: system_cache_root_dir(&config_folder),
                    scope: SkillScope::System,
                    file_system: Arc::clone(&LOCAL_FS),
                    plugin_id: None,
                    plugin_namespace: None,
                    plugin_root: None,
                });
            }
            ConfigLayerSource::System { .. } => {
                // The system config layer lives under `/etc/codex/` on Unix, so treat
                // `/etc/codex/skills` as admin-scoped skills.
                roots.push(SkillRoot {
                    path: config_folder.join(SKILLS_DIR_NAME),
                    scope: SkillScope::Admin,
                    file_system: Arc::clone(&LOCAL_FS),
                    plugin_id: None,
                    plugin_namespace: None,
                    plugin_root: None,
                });
            }
            ConfigLayerSource::Mdm { .. }
            | ConfigLayerSource::CloudBaseline { .. }
            | ConfigLayerSource::EnterpriseManaged { .. }
            | ConfigLayerSource::CloudSystemOverlay { .. }
            | ConfigLayerSource::SessionFlags
            | ConfigLayerSource::LegacyManagedConfigTomlFromFile { .. }
            | ConfigLayerSource::LegacyManagedConfigTomlFromMdm => {}
        }
    }

    roots
}

async fn repo_agents_skill_roots(
    fs: Option<Arc<dyn ExecutorFileSystem>>,
    config_layer_stack: &ConfigLayerStack,
    cwd: &AbsolutePathBuf,
    sandbox: Option<&FileSystemSandboxContext>,
) -> (Vec<SkillRoot>, Vec<SkillError>) {
    let Some(fs) = fs else {
        return (Vec::new(), Vec::new());
    };
    let mut errors = Vec::new();
    let project_root = match config_layer_stack.project_discovery() {
        Some(discovery) if sandbox.is_none() && discovery.matches(cwd, fs.as_ref()) => {
            discovery.project_root().clone()
        }
        _ => {
            let project_root_markers = project_root_markers_from_stack(config_layer_stack);
            find_project_root(fs.as_ref(), cwd, &project_root_markers, sandbox, &mut errors).await
        }
    };
    let dirs = dirs_between_project_root_and_cwd(cwd, &project_root);
    let mut roots = Vec::new();
    for dir in dirs {
        let agents_skills = dir.join(AGENTS_DIR_NAME).join(SKILLS_DIR_NAME);
        let agents_skills_uri = PathUri::from_abs_path(&agents_skills);
        match fs.get_metadata(&agents_skills_uri, sandbox).await {
            Ok(metadata) if metadata.is_directory => roots.push(SkillRoot {
                path: agents_skills,
                scope: SkillScope::Repo,
                file_system: Arc::clone(&fs),
                plugin_id: None,
                plugin_namespace: None,
                plugin_root: None,
            }),
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => roots.push(SkillRoot {
                // Absence is a catalog dependency too. Keep the candidate so
                // the watcher can cover creation through its ancestor fallback.
                path: agents_skills,
                scope: SkillScope::Repo,
                file_system: Arc::clone(&fs),
                plugin_id: None,
                plugin_namespace: None,
                plugin_root: None,
            }),
            Err(err) => {
                errors.push(SkillError {
                    message: format!("failed to stat repo skills root: {err:#}"),
                    path: agents_skills,
                    is_warning: true,
                });
            }
        }
    }
    (roots, errors)
}

fn project_root_markers_from_stack(config_layer_stack: &ConfigLayerStack) -> Vec<String> {
    let mut merged = TomlValue::Table(toml::map::Map::new());
    for layer in config_layer_stack.get_layers(
        ConfigLayerStackOrdering::LowestPrecedenceFirst,
        /*include_disabled*/ false,
    ) {
        if matches!(layer.name, ConfigLayerSource::Project { .. }) {
            continue;
        }
        merge_toml_values(&mut merged, &layer.config);
    }

    match project_root_markers_from_config(&merged) {
        Ok(Some(markers)) => markers,
        Ok(None) => default_project_root_markers(),
        Err(err) => {
            tracing::warn!("invalid project_root_markers: {err}");
            default_project_root_markers()
        }
    }
}

async fn find_project_root(
    fs: &dyn ExecutorFileSystem,
    cwd: &AbsolutePathBuf,
    project_root_markers: &[String],
    sandbox: Option<&FileSystemSandboxContext>,
    errors: &mut Vec<SkillError>,
) -> AbsolutePathBuf {
    if project_root_markers.is_empty() {
        return cwd.clone();
    }

    for ancestor in cwd.ancestors() {
        // Materialize the futures before awaiting so the borrowed marker iterator's
        // closure does not become part of the Send future used by session tasks.
        let probes = project_root_markers
            .iter()
            .map(|marker| {
                let marker_path = ancestor.join(marker);
                async move {
                    let marker_path_uri = PathUri::from_abs_path(&marker_path);
                    let result = fs.get_metadata(&marker_path_uri, sandbox).await;
                    (marker_path, result)
                }
            })
            .collect::<Vec<_>>();
        let mut probes = futures::stream::iter(probes).buffer_unordered(MAX_CONCURRENT_SKILL_LOADS);
        let mut found = false;
        while let Some((marker_path, result)) = probes.next().await {
            match result {
                Ok(_) => {
                    found = true;
                    break;
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    if retryable_skill_io(&err) {
                        errors.push(SkillError {
                            path: marker_path,
                            message: format!("failed to stat project root marker: {err:#}"),
                            is_warning: true,
                        });
                    }
                }
            }
        }
        drop(probes);
        if found {
            return ancestor;
        }
    }

    cwd.clone()
}

fn dirs_between_project_root_and_cwd(
    cwd: &AbsolutePathBuf,
    project_root: &AbsolutePathBuf,
) -> Vec<AbsolutePathBuf> {
    let mut dirs = cwd
        .ancestors()
        .scan(false, |done, dir| {
            if *done {
                None
            } else {
                if &dir == project_root {
                    *done = true;
                }
                Some(dir)
            }
        })
        .collect::<Vec<_>>();
    dirs.reverse();
    dirs
}

fn dedupe_skill_roots_by_path(roots: &mut Vec<SkillRoot>) {
    let mut seen = HashSet::new();
    roots.retain(|root| {
        let source = (!root.file_system.uses_host_native_paths())
            .then(|| crate::service::FileSystemIdentity(Arc::clone(&root.file_system)));
        seen.insert((root.path.clone(), source))
    });
}

async fn canonicalize_for_skill_identity(
    fs: &dyn ExecutorFileSystem,
    path: &AbsolutePathBuf,
    sandbox: Option<&FileSystemSandboxContext>,
    outcome: &mut SkillLoadOutcome,
) -> AbsolutePathBuf {
    let path_uri = PathUri::from_abs_path(path);
    outcome.discovery_dependencies.insert(path.clone());
    match fs.canonicalize(&path_uri, sandbox).await.and_then(|path| path.to_abs_path()) {
        Ok(resolved) => {
            outcome.discovery_dependencies.insert(resolved.clone());
            resolved
        }
        Err(error) => {
            if retryable_skill_io(&error) {
                outcome.has_retryable_read_failures = true;
                outcome.errors.push(SkillError {
                    path: path.clone(),
                    message: format!("could not confirm skill root identity: {error}"),
                    is_warning: true,
                });
            }
            path.clone()
        }
    }
}

async fn load_skills_under_root(
    fs: &dyn ExecutorFileSystem,
    root: &AbsolutePathBuf,
    scope: SkillScope,
    plugin_id: Option<&str>,
    plugin_namespace: Option<&str>,
    plugin_root: Option<&AbsolutePathBuf>,
    sandbox: Option<&FileSystemSandboxContext>,
    outcome: &mut SkillLoadOutcome,
) {
    let plugin_root = match plugin_root {
        Some(plugin_root) => Some(canonicalize_for_skill_identity(fs, plugin_root, sandbox, outcome).await),
        None => None,
    };
    let directory_symlinks = match scope {
        SkillScope::User | SkillScope::Repo | SkillScope::Admin => DirectorySymlinkPolicy::Follow,
        SkillScope::System => DirectorySymlinkPolicy::Ignore,
    };
    let SkillDiscovery {
        skills,
        plugin_roots,
        mut namespace_roots,
        warnings,
        has_retryable_read_failures,
    } = discover_skills(
        fs,
        &PathUri::from_abs_path(root),
        // Preserve host discovery behavior: directory aliases are scope-dependent, while hidden
        // directories are skipped unless reached through a visible alias.
        SkillDiscoveryOptions {
            directory_symlinks,
            hidden_directories: HiddenDirectoryPolicy::Skip,
        },
        sandbox,
    )
    .await;
    outcome.has_retryable_read_failures |= has_retryable_read_failures;
    for warning in warnings {
        error!("{warning}");
        outcome.errors.push(SkillError {
            path: root.clone(),
            message: warning,
            is_warning: false,
        });
    }
    // Empty and missing roots cannot inherit a skill namespace. Preserve scan
    // diagnostics above, but do not probe ancestor manifests for unused names.
    if skills.is_empty() {
        return;
    }
    let root_uri = PathUri::from_abs_path(root);
    let skill_count = skills.len();
    // Identity resolution and parsing share the one I/O bound instead of
    // running as two phases. Slots are granted in request order and every
    // skill asks for its identity slot first, so a parse only takes a slot no
    // identity request is waiting for, and never waits for unrelated identities.
    let io_slots = tokio::sync::Semaphore::new(MAX_CONCURRENT_SKILL_LOADS);
    let (identity_tx, mut identity_rx) = tokio::sync::mpsc::unbounded_channel();
    let skill_results = futures::stream::iter(skills.into_iter().enumerate())
        .map(|(index, skill)| {
            let plugin_root = plugin_root.as_ref();
            let io_slots = &io_slots;
            let identity_tx = identity_tx.clone();
            async move {
                let slot = io_slots.acquire().await;
                let (path_uri, retryable_error) = match fs.canonicalize(&skill.path, sandbox).await {
                    Ok(path) => (path, None),
                    Err(error) => (skill.path.clone(), retryable_skill_io(&error).then(|| error.to_string())),
                };
                drop(slot);
                let path = match path_uri.to_abs_path() {
                    Ok(path) => path,
                    Err(err) => {
                        error!("failed to convert discovered skill path {path_uri}: {err}");
                        let _ = identity_tx.send((index, None, Some(err.to_string())));
                        return None;
                    }
                };
                // Exactly one identity report per skill, sent before its parse.
                let _ = identity_tx.send((
                    index,
                    Some((skill.path.clone(), path.clone(), path_uri.clone())),
                    retryable_error,
                ));
                let skill = ResolvedDiscoveredSkill { skill, path, path_uri };
                let _slot = io_slots.acquire().await;
                let result = parse_skill_file(
                    fs,
                    &skill.skill,
                    &skill.path,
                    &skill.path_uri,
                    scope,
                    plugin_id,
                    plugin_root,
                    sandbox,
                )
                .await;
                Some((index, skill.path, skill.path_uri, result))
            }
        })
        .buffer_unordered(skill_count)
        .filter_map(futures::future::ready)
        .collect::<Vec<_>>()
        .boxed();
    let namespace_resolver = async {
        // Namespace discovery needs every identity; parsing does not wait for it.
        let mut identities = Vec::with_capacity(skill_count);
        while identities.len() < skill_count {
            let Some(identity) = identity_rx.recv().await else {
                break;
            };
            identities.push(identity);
        }
        identities.sort_unstable_by_key(|(index, _, _)| *index);
        let resolved = identities.iter().filter_map(|(_, identity, _)| identity.as_ref());
        namespace_roots.extend(resolved.clone().filter_map(|(discovered, _, path_uri)| {
            (path_uri != discovered).then(|| path_uri.parent()).flatten()
        }));
        let skill_paths = resolved
            .map(|(_, _, path_uri)| path_uri.clone())
            .collect::<Vec<_>>();
        let namespace = match plugin_namespace {
            Some(namespace) => (
                SkillNamespaceResolver::with_provided_namespace(namespace),
                Vec::new(),
            ),
            None => {
                SkillNamespaceResolver::discover(
                    fs,
                    &root_uri,
                    &skill_paths,
                    plugin_roots,
                    namespace_roots,
                    sandbox,
                )
                .await
            }
        };
        (namespace, identities)
    };
    let (((namespace_resolver, warnings), identities), mut skill_results) =
        tokio::join!(namespace_resolver, skill_results);
    // Reported in discovery order ahead of namespace and parse results.
    for (_, identity, error) in &identities {
        if let Some(error) = error {
            outcome.has_retryable_read_failures = true;
            let path = identity
                .as_ref()
                .map_or_else(|| root.clone(), |(_, path, _)| path.clone());
            outcome.errors.push(SkillError {
                path,
                message: format!("skill path identity could not be established: {error}"),
                is_warning: true,
            });
        }
    }
    outcome.discovery_dependencies.extend(
        identities
            .iter()
            .filter_map(|(_, identity, _)| identity.as_ref().map(|(_, path, _)| path.clone())),
    );
    outcome.discovery_dependencies.extend(namespace_resolver.manifest_dependencies());
    outcome.has_retryable_read_failures |= !warnings.is_empty();
    for warning in warnings {
        error!("{warning}");
        outcome.errors.push(SkillError {
            path: root.clone(),
            message: warning,
            is_warning: false,
        });
    }
    skill_results.sort_unstable_by_key(|(index, _, _, _)| *index);
    for (_, path, path_uri, result) in skill_results {
        if matches!(&result, Err(SkillParseError::Read(error)) if retryable_skill_io(error)) {
            outcome.has_retryable_read_failures = true;
        }
        let result = result
            .map_err(|err| err.to_string())
            .and_then(|(mut skill, errors, retryable)| {
                outcome.has_retryable_read_failures |= retryable;
                outcome.errors.extend(errors);
                skill.name = namespace_resolver
                    .for_skill(&root_uri, &path_uri)
                    .qualify(&skill.name);
                validate_len(&skill.name, MAX_QUALIFIED_NAME_LEN, "qualified name")
                    .map_err(|err| err.to_string())?;
                Ok(skill)
            });
        match result {
            Ok(skill) => outcome.skills.push(skill),
            Err(err) => {
                outcome.errors.push(SkillError { path, message: err, is_warning: false })
            }
        }
    }
}

async fn parse_skill_file(
    fs: &dyn ExecutorFileSystem,
    skill: &DiscoveredSkill,
    path: &AbsolutePathBuf,
    path_uri: &PathUri,
    scope: SkillScope,
    plugin_id: Option<&str>,
    plugin_root: Option<&AbsolutePathBuf>,
    sandbox: Option<&FileSystemSandboxContext>,
) -> Result<(SkillMetadata, Vec<SkillError>, bool), SkillParseError> {
    let metadata_path = path_uri
        .parent()
        .and_then(|parent| parent.join(SKILLS_METADATA_DIR).ok())
        .and_then(|directory| directory.join(SKILLS_METADATA_FILENAME).ok());
    let metadata = if skill.path.parent() != path_uri.parent() {
        // Alias directory observations do not establish target metadata presence.
        metadata_path.map(SkillMetadataDiscovery::Probe)
    } else {
        match &skill.metadata {
            SkillMetadataDiscovery::Present(_) => metadata_path.map(SkillMetadataDiscovery::Present),
            SkillMetadataDiscovery::Probe(_) => metadata_path.map(SkillMetadataDiscovery::Probe),
            SkillMetadataDiscovery::Absent => None,
        }
    }
    .unwrap_or(SkillMetadataDiscovery::Absent);
    let (contents, loaded_metadata) = tokio::join!(
        read_skill_frontmatter(fs, path_uri, sandbox),
        load_skill_metadata(fs, path, &metadata, plugin_root, sandbox),
    );
    let contents = contents.map_err(SkillParseError::Read)?;
    let ParsedSkillFrontmatter {
        name: base_name,
        description,
        short_description,
    } = parse_skill_frontmatter_metadata_inner(&contents, || default_skill_name(path))?;
    let LoadedSkillMetadata {
        interface,
        dependencies,
        policy,
        diagnostics,
    } = loaded_metadata?;

    let errors = if let Some(skill_dir) = path.parent() {
        diagnostics
            .into_iter()
            .map(|message| SkillError {
                path: skill_dir.join("agents/openai.yaml"),
                message,
                is_warning: true,
            })
            .collect()
    } else {
        // Metadata loading returns no diagnostics when the skill has no parent.
        Vec::new()
    };

    Ok((
        SkillMetadata {
            source: None,
            name: base_name,
            description,
            short_description,
            interface,
            dependencies,
            policy,
            path_to_skills_md: path.clone(),
            discovery_paths: skill
                .path
                .to_abs_path()
                .ok()
                .filter(|discovered| discovered != path)
                .into_iter()
                .collect(),
            scope,
            plugin_id: plugin_id.map(str::to_string),
        },
        errors,
        false,
    ))
}

fn parse_skill_frontmatter_metadata_inner(
    contents: &str,
    default_name: impl FnOnce() -> String,
) -> Result<ParsedSkillFrontmatter, SkillParseError> {
    let frontmatter = extract_frontmatter(contents).ok_or(SkillParseError::MissingFrontmatter)?;

    let parsed: SkillFrontmatter = match serde_yaml::from_str(&frontmatter) {
        Ok(parsed) => Ok(parsed),
        Err(original_error) => match repair_frontmatter_scalar_fields(&frontmatter) {
            // Some third-party skills use prose like `description: Build for AWS: ECS`
            // or `argument-hint: <duration: e.g. 7d>`. Keep the repair line-oriented
            // so unrelated invalid YAML still surfaces.
            Some(repaired_frontmatter) => {
                serde_yaml::from_str(&repaired_frontmatter).map_err(|_| original_error)
            }
            None => Err(original_error),
        },
    }
    .map_err(SkillParseError::InvalidYaml)?;

    let name = parsed
        .name
        .as_deref()
        .map(sanitize_single_line)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(default_name);
    let description = parsed
        .description
        .as_deref()
        .map(sanitize_single_line)
        .unwrap_or_default();
    let short_description = parsed
        .metadata
        .short_description
        .as_deref()
        .map(sanitize_single_line)
        .filter(|value| !value.is_empty());

    validate_len(&name, MAX_NAME_LEN, "name")?;
    if description.is_empty() {
        return Err(SkillParseError::MissingField("description"));
    }

    Ok(ParsedSkillFrontmatter {
        name,
        description,
        short_description,
    })
}

fn default_skill_name(path: &AbsolutePathBuf) -> String {
    path.parent()
        .and_then(|parent| {
            parent
                .file_name()
                .and_then(|name| name.to_str())
                .map(sanitize_single_line)
        })
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "skill".to_string())
}

fn retryable_skill_io(error: &io::Error) -> bool {
    !matches!(
        error.kind(),
        io::ErrorKind::InvalidData
            | io::ErrorKind::InvalidInput
            | io::ErrorKind::FileTooLarge
            | io::ErrorKind::Unsupported
    )
}

fn parse_optional_metadata<T: serde::de::DeserializeOwned + 'static>(
    value: Option<serde_yaml::Value>,
    field: &str,
    diagnostics: &mut Vec<String>,
) -> Option<T> {
    match value.map(serde_yaml::from_value).transpose() {
        Ok(value) => value,
        Err(error) => {
            diagnostics.push(format!("ignoring invalid skill metadata field `{field}`: {error}"));
            None
        }
    }
}

async fn load_skill_metadata(
    fs: &dyn ExecutorFileSystem,
    skill_path: &AbsolutePathBuf,
    metadata: &SkillMetadataDiscovery,
    plugin_root: Option<&AbsolutePathBuf>,
    sandbox: Option<&FileSystemSandboxContext>,
) -> Result<LoadedSkillMetadata, SkillParseError> {
    let Some(skill_dir) = skill_path.parent() else {
        return Ok(LoadedSkillMetadata::default());
    };
    let metadata_path = match metadata {
        SkillMetadataDiscovery::Absent => return Ok(LoadedSkillMetadata::default()),
        SkillMetadataDiscovery::Present(path) => path,
        SkillMetadataDiscovery::Probe(path) => {
            match fs.get_metadata(path, sandbox).await {
                Ok(metadata) if metadata.is_file => {}
                Ok(_) => return Ok(LoadedSkillMetadata::default()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(LoadedSkillMetadata::default());
                }
                Err(error) => return Err(SkillParseError::Read(io::Error::new(
                    error.kind(), format!("could not inspect skill policy at {path}: {error}"),
                ))),
            }
            path
        }
    };

    let contents = fs.read_file_text(metadata_path, sandbox).await.map_err(|error| {
        SkillParseError::Read(io::Error::new(
            error.kind(), format!("could not read skill policy at {metadata_path}: {error}"),
        ))
    })?;
    let _guard = AbsolutePathBufGuard::new(skill_dir.as_path());
    // Policy is not optional when the document is present but cannot be decoded.
    // A bad presentation field, on the other hand, cannot discard valid policy.
    let parsed: SkillMetadataFile = serde_yaml::from_str(&contents).map_err(|error| {
        SkillParseError::InvalidField {
            field: SKILLS_METADATA_FILENAME,
            reason: error.to_string(),
        }
    })?;
    let mut diagnostics = Vec::new();
    let interface = parse_optional_metadata(parsed.interface, "interface", &mut diagnostics);
    let dependencies = parse_optional_metadata(parsed.dependencies, "dependencies", &mut diagnostics);
    Ok(LoadedSkillMetadata {
        interface: resolve_interface(&mut diagnostics, interface, &skill_dir, plugin_root),
        dependencies: resolve_dependencies(&mut diagnostics, dependencies),
        policy: resolve_policy(parsed.policy),
        diagnostics,
    })
}

fn resolve_interface(
    diagnostics: &mut Vec<String>,
    interface: Option<Interface>,
    skill_dir: &AbsolutePathBuf,
    plugin_root: Option<&AbsolutePathBuf>,
) -> Option<SkillInterface> {
    let interface = interface?;
    let interface = SkillInterface {
        display_name: resolve_str(
            diagnostics,
            interface.display_name,
            MAX_NAME_LEN,
            "interface.display_name",
        ),
        short_description: resolve_str(
            diagnostics,
            interface.short_description,
            MAX_SHORT_DESCRIPTION_LEN,
            "interface.short_description",
        ),
        icon_small: resolve_asset_path(
            diagnostics,
            skill_dir,
            plugin_root,
            "interface.icon_small",
            interface.icon_small,
        ),
        icon_large: resolve_asset_path(
            diagnostics,
            skill_dir,
            plugin_root,
            "interface.icon_large",
            interface.icon_large,
        ),
        brand_color: resolve_color_str(diagnostics, interface.brand_color, "interface.brand_color"),
        default_prompt: resolve_str(
            diagnostics,
            interface.default_prompt,
            MAX_DEFAULT_PROMPT_LEN,
            "interface.default_prompt",
        ),
    };
    let has_fields = interface.display_name.is_some()
        || interface.short_description.is_some()
        || interface.icon_small.is_some()
        || interface.icon_large.is_some()
        || interface.brand_color.is_some()
        || interface.default_prompt.is_some();
    if has_fields { Some(interface) } else { None }
}

fn resolve_dependencies(
    diagnostics: &mut Vec<String>,
    dependencies: Option<Dependencies>,
) -> Option<SkillDependencies> {
    let dependencies = dependencies?;
    let tools: Vec<SkillToolDependency> = dependencies
        .tools
        .into_iter()
        .filter_map(|tool| resolve_dependency_tool(diagnostics, tool))
        .collect();
    if tools.is_empty() {
        None
    } else {
        Some(SkillDependencies { tools })
    }
}

fn resolve_policy(policy: Option<Policy>) -> Option<SkillPolicy> {
    policy.map(|policy| SkillPolicy {
        allow_implicit_invocation: policy.allow_implicit_invocation,
        products: policy.products,
    })
}

fn resolve_dependency_tool(
    diagnostics: &mut Vec<String>,
    tool: DependencyTool,
) -> Option<SkillToolDependency> {
    let r#type = resolve_required_str(
        diagnostics,
        tool.kind,
        MAX_DEPENDENCY_TYPE_LEN,
        "dependencies.tools.type",
    )?;
    let value = resolve_required_str(
        diagnostics,
        tool.value,
        MAX_DEPENDENCY_VALUE_LEN,
        "dependencies.tools.value",
    )?;
    let description = resolve_str(
        diagnostics,
        tool.description,
        MAX_DEPENDENCY_DESCRIPTION_LEN,
        "dependencies.tools.description",
    );
    let transport = resolve_str(
        diagnostics,
        tool.transport,
        MAX_DEPENDENCY_TRANSPORT_LEN,
        "dependencies.tools.transport",
    );
    let command = tool.command.and_then(|command| {
        let command = command.trim();
        match validate_len(command, MAX_DEPENDENCY_COMMAND_LEN, "dependencies.tools.command") {
            Ok(()) if !command.contains('\0') => Some(command.to_owned()),
            Ok(()) => {
                diagnostics.push("ignoring dependencies.tools.command: contains NUL".to_owned());
                None
            }
            Err(error) => {
                diagnostics.push(format!("ignoring {error}"));
                None
            }
        }
    });
    let url = resolve_str(
        diagnostics,
        tool.url,
        MAX_DEPENDENCY_URL_LEN,
        "dependencies.tools.url",
    );

    Some(SkillToolDependency {
        r#type,
        value,
        description,
        transport,
        command,
        url,
    })
}

fn resolve_asset_path(
    diagnostics: &mut Vec<String>,
    skill_dir: &AbsolutePathBuf,
    plugin_root: Option<&AbsolutePathBuf>,
    field: &'static str,
    path: Option<PathBuf>,
) -> Option<AbsolutePathBuf> {
    // Icons must stay under the skill's assets directory. Plugin skills may
    // also share icons from the plugin-level assets directory.
    let path = path?;
    if path.as_os_str().is_empty() {
        return None;
    }

    let assets_dir = skill_dir.join("assets");
    if path.is_absolute() {
        diagnostics.push(format!(
            "ignoring {field}: icon must be a relative assets path (not {})",
            assets_dir.display()
        ));
        return None;
    }

    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(component) => normalized.push(component),
            Component::ParentDir => {
                return resolve_plugin_shared_asset_path(
                    diagnostics,
                    skill_dir,
                    plugin_root,
                    field,
                    &path,
                );
            }
            _ => {
                diagnostics.push(format!("ignoring {field}: icon path must be under assets/"));
                return None;
            }
        }
    }

    let mut components = normalized.components();
    match components.next() {
        Some(Component::Normal(component)) if component == "assets" => {}
        _ => {
            diagnostics.push(format!("ignoring {field}: icon path must be under assets/"));
            return None;
        }
    }

    Some(skill_dir.join(normalized))
}

fn resolve_plugin_shared_asset_path(
    diagnostics: &mut Vec<String>,
    skill_dir: &AbsolutePathBuf,
    plugin_root: Option<&AbsolutePathBuf>,
    field: &'static str,
    path: &Path,
) -> Option<AbsolutePathBuf> {
    let Some(plugin_root) = plugin_root else {
        diagnostics.push(format!("ignoring {field}: icon path must not contain '..'"));
        return None;
    };

    let plugin_assets_dir = lexically_normalize(plugin_root.join("assets").as_path());
    let resolved = lexically_normalize(skill_dir.join(path).as_path());
    if !resolved.starts_with(&plugin_assets_dir) {
        diagnostics.push(format!(
            "ignoring {field}: icon path with '..' must resolve under plugin assets/"
        ));
        return None;
    }

    AbsolutePathBuf::try_from(resolved)
        .map_err(|err| {
            diagnostics.push(format!(
                "ignoring {field}: icon path must resolve to an absolute path: {err}"
            ));
            err
        })
        .ok()
}

fn lexically_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
        }
    }
    normalized
}

fn sanitize_single_line(raw: &str) -> String {
    let mut words = raw.split_whitespace();
    let mut sanitized = words.next().unwrap_or_default().to_owned();
    for word in words {
        sanitized.push(' ');
        sanitized.push_str(word);
    }
    sanitized
}

fn repair_frontmatter_scalar_fields(frontmatter: &str) -> Option<String> {
    let mut changed = false;
    let mut block_scalar_indent: Option<usize> = None;
    let mut repaired_lines: Vec<std::borrow::Cow<'_, str>> = Vec::new();
    for line in frontmatter.lines() {
        let indent = line.len() - line.trim_start_matches(' ').len();
        if let Some(block_indent) = block_scalar_indent {
            if line.trim().is_empty() || indent > block_indent {
                repaired_lines.push(std::borrow::Cow::Borrowed(line));
                continue;
            }
            block_scalar_indent = None;
        }

        let Some((key, value)) = line.split_once(':') else {
            repaired_lines.push(std::borrow::Cow::Borrowed(line));
            continue;
        };
        if key.trim().is_empty() || !value.chars().next().is_none_or(char::is_whitespace) {
            repaired_lines.push(std::borrow::Cow::Borrowed(line));
            continue;
        }

        let trimmed_start = value.trim_start();
        if trimmed_start.starts_with(['[', '{'])
            && serde_yaml::from_str::<serde_yaml::Value>(trimmed_start).is_ok()
        {
            repaired_lines.push(std::borrow::Cow::Borrowed(line));
            continue;
        }
        let leading_whitespace = &value[..value.len() - trimmed_start.len()];
        let mut scalar = trimmed_start;
        let mut comment = "";
        for (index, character) in trimmed_start.char_indices() {
            if character == '#'
                && (index == 0
                    || trimmed_start[..index]
                        .chars()
                        .next_back()
                        .is_some_and(char::is_whitespace))
            {
                let comment_start = trimmed_start[..index].trim_end().len();
                scalar = &trimmed_start[..comment_start];
                comment = &trimmed_start[comment_start..];
                break;
            }
        }

        let scalar = scalar.trim_end();
        let Some(first_char) = scalar.chars().next() else {
            repaired_lines.push(std::borrow::Cow::Borrowed(line));
            continue;
        };
        if matches!(first_char, '|' | '>') {
            block_scalar_indent = Some(indent);
            repaired_lines.push(std::borrow::Cow::Borrowed(line));
            continue;
        }
        if matches!(first_char, '\'' | '"') {
            repaired_lines.push(std::borrow::Cow::Borrowed(line));
            continue;
        }
        let mut has_colon_separator = false;
        let mut chars = scalar.chars().peekable();
        while let Some(character) = chars.next() {
            if character == ':'
                && matches!(chars.peek(), Some(next_character) if next_character.is_whitespace())
            {
                has_colon_separator = true;
                break;
            }
        }
        let invalid_flow_like_scalar = matches!(first_char, '[' | '{' | '@' | '`')
            && serde_yaml::from_str::<serde_yaml::Value>(scalar).is_err();
        if !has_colon_separator && !invalid_flow_like_scalar {
            repaired_lines.push(std::borrow::Cow::Borrowed(line));
            continue;
        }

        let quoted_scalar = format!("'{}'", scalar.replace('\'', "''"));
        repaired_lines.push(std::borrow::Cow::Owned(format!(
            "{key}:{leading_whitespace}{quoted_scalar}{comment}"
        )));
        changed = true;
    }
    changed.then(|| repaired_lines.join("\n"))
}

fn validate_len(
    value: &str,
    max_len: usize,
    field_name: &'static str,
) -> Result<(), SkillParseError> {
    if value.is_empty() {
        return Err(SkillParseError::MissingField(field_name));
    }
    if value.len() > max_len && value.chars().nth(max_len).is_some() {
        return Err(SkillParseError::InvalidField {
            field: field_name,
            reason: format!("exceeds maximum length of {max_len} characters"),
        });
    }
    Ok(())
}

fn resolve_str(
    diagnostics: &mut Vec<String>,
    value: Option<String>,
    max_len: usize,
    field: &'static str,
) -> Option<String> {
    let value = value?;
    let value = sanitize_single_line(&value);
    if value.is_empty() {
        diagnostics.push(format!("ignoring {field}: value is empty"));
        return None;
    }
    if value.len() > max_len && value.chars().nth(max_len).is_some() {
        diagnostics.push(format!(
            "ignoring {field}: exceeds maximum length of {max_len} characters"
        ));
        return None;
    }
    Some(value)
}

fn resolve_required_str(
    diagnostics: &mut Vec<String>,
    value: Option<String>,
    max_len: usize,
    field: &'static str,
) -> Option<String> {
    let Some(value) = value else {
        diagnostics.push(format!("ignoring {field}: value is missing"));
        return None;
    };
    resolve_str(diagnostics, Some(value), max_len, field)
}

fn resolve_color_str(
    diagnostics: &mut Vec<String>,
    value: Option<String>,
    field: &'static str,
) -> Option<String> {
    let value = value?;
    let value = value.trim();
    if value.is_empty() {
        diagnostics.push(format!("ignoring {field}: value is empty"));
        return None;
    }
    let mut chars = value.chars();
    if value.len() == 7 && chars.next() == Some('#') && chars.all(|c| c.is_ascii_hexdigit()) {
        Some(value.to_string())
    } else {
        diagnostics.push(format!("ignoring {field}: expected #RRGGBB, got {value}"));
        None
    }
}

/// Retain only metadata, but drain and validate the complete source just as the
/// former collecting UTF-8 read did. Streaming owners preserve their read caps.
async fn read_skill_frontmatter(
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
) -> io::Result<String> {
    #[derive(Default)]
    struct Prefix {
        retained: String,
        line: String,
        opened: bool,
        finished: bool,
    }
    impl Prefix {
        fn finish_line(&mut self) {
            if self.finished {
                return;
            }
            if !self.opened {
                let line = self.line.strip_prefix('\u{feff}').unwrap_or(&self.line);
                if line.trim() != "---" {
                    self.finished = true;
                    self.line.clear();
                    return;
                }
                self.opened = true;
            } else if self.line.trim_end() == "---" {
                self.finished = true;
            }
            self.retained.push_str(&self.line);
            self.line.clear();
        }

        fn push(&mut self, text: &str) {
            for part in text.split_inclusive('\n') {
                if self.finished {
                    break;
                }
                self.line.push_str(part);
                if part.ends_with('\n') {
                    self.finish_line();
                } else if !self.opened {
                    let line = self.line.strip_prefix('\u{feff}').unwrap_or(&self.line).trim();
                    if !"---".starts_with(line) {
                        self.finished = true;
                        self.line.clear();
                    }
                }
            }
        }
    }
    let mut stream = fs.read_file_metadata_stream(path, sandbox).await?;
    let mut prefix = Prefix::default();
    let mut pending = Vec::new();
    let mut invalid_utf8 = None;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        // Read/I/O/size errors still precede UTF-8 decoding errors.
        if invalid_utf8.is_some() {
            continue;
        }
        pending.extend_from_slice(&chunk);
        let valid_len = match std::str::from_utf8(&pending) {
            Ok(text) => {
                prefix.push(text);
                pending.clear();
                continue;
            }
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            Err(error) => {
                invalid_utf8 = Some(error);
                pending.clear();
                continue;
            }
        };
        let text = std::str::from_utf8(&pending[..valid_len])
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        prefix.push(text);
        pending.drain(..valid_len);
    }
    if let Some(error) = invalid_utf8 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, error));
    }
    if !pending.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "incomplete UTF-8 in skill source"));
    }
    prefix.finish_line();
    Ok(prefix.retained)
}

fn extract_frontmatter(contents: &str) -> Option<String> {
    // Windows editors commonly save UTF-8 with a BOM; it must not hide the opening delimiter.
    let contents = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    let mut lines = contents.lines();
    if !matches!(lines.next(), Some(line) if line.trim() == "---") {
        return None;
    }

    let mut frontmatter_lines: Vec<&str> = Vec::new();
    let mut found_closing = false;
    for line in lines.by_ref() {
        if line.trim_end() == "---" {
            found_closing = true;
            break;
        }
        frontmatter_lines.push(line);
    }

    if frontmatter_lines.is_empty() || !found_closing {
        return None;
    }

    Some(frontmatter_lines.join("\n"))
}
