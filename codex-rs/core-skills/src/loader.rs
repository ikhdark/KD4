mod discovery;
mod environment;
mod namespace;
mod parse;
mod roots;

pub use environment::EnvironmentSkillLoadOutcome;
pub use environment::EnvironmentSkillMetadata;
pub use environment::load_environment_skills_from_root;
pub(crate) use roots::skill_roots;

use crate::model::SkillError;
use crate::model::SkillLoadOutcome;
use crate::model::SkillMetadata;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::FileSystemSandboxContext;
use codex_protocol::protocol::SkillScope;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use discovery::DirectorySymlinkPolicy;
use discovery::DiscoveredSkill;
use discovery::HiddenDirectoryPolicy;
use discovery::MAX_CONCURRENT_SKILL_LOADS;
use discovery::SkillDiscovery;
use discovery::SkillDiscoveryOptions;
use discovery::discover_skills;
use futures::FutureExt;
use futures::StreamExt;
use namespace::SkillNamespaceResolver;
use parse::SkillParseError;
use parse::parse_skill_file;
use parse::validate_len;
use std::collections::HashSet;
use std::io;
use std::sync::Arc;
use tracing::error;

pub(crate) const SKILLS_FILENAME: &str = "SKILL.md";
const SKILLS_METADATA_DIR: &str = "agents";
const SKILLS_METADATA_FILENAME: &str = "openai.yaml";
const MAX_QUALIFIED_NAME_LEN: usize = 128;
// Traversal depth from the skills root.
const MAX_SCAN_DEPTH: usize = 6;
const MAX_SKILLS_DIRS_PER_ROOT: usize = 2000;

struct ResolvedDiscoveredSkill {
    skill: DiscoveredSkill,
    path: AbsolutePathBuf,
    path_uri: PathUri,
}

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
        (plugin_id.as_deref(), plugin_namespace.as_deref(), plugin_root.as_ref()),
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
                file_system: crate::model::FileSystemIdentity(Arc::clone(&file_system)),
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
    (plugin_id, plugin_namespace, plugin_root): (Option<&str>, Option<&str>, Option<&AbsolutePathBuf>),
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
                    (plugin_id, plugin_root),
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

fn retryable_skill_io(error: &io::Error) -> bool {
    !matches!(
        error.kind(),
        io::ErrorKind::InvalidData
            | io::ErrorKind::InvalidInput
            | io::ErrorKind::FileTooLarge
            | io::ErrorKind::Unsupported
    )
}
