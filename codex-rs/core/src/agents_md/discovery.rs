//! Owns finding the AGENTS.md files that apply to a directory.

use std::io;
use std::sync::Arc;

use codex_config::default_project_root_markers;
use codex_exec_server::ExecutorFileSystem;
use codex_file_system::FindUpErrorPolicy;
use codex_file_system::find_nearest_native_ancestor_with_markers;
use codex_otel::MetricsClient;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use futures::StreamExt;
use serde::Deserialize;
use serde::Serialize;

use crate::config::Config;
use crate::project_discovery::DiscoveryConsumer;
use crate::project_discovery::DiscoveryOutcome;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::session::turn_context::TurnEnvironment;
use super::nested::NestedScope;

/// Default filename scanned for AGENTS.md instructions.
pub const DEFAULT_AGENTS_MD_FILENAME: &str = "AGENTS.md";

/// Preferred local override for AGENTS.md instructions.
pub const LOCAL_AGENTS_MD_FILENAME: &str = "AGENTS.override.md";

pub(super) const MAX_CONCURRENT_DIRECTORY_SEARCHES: usize = 8;

enum ProjectDiscoveryReuse {
    Hit(AbsolutePathBuf),
    Miss(DiscoveryOutcome),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct ProjectDocCandidate {
    pub(super) path: PathUri,
    pub(super) size: u64,
    /// Directory whose candidate precedence selected this source.
    /// In-memory discovery evidence; the accepted source format is unchanged.
    #[serde(skip)]
    pub(super) lookup_directory: Option<AbsolutePathBuf>,
}

pub(crate) struct ProjectInstructionsDiscovery {
    pub(super) workspace: Option<EnvironmentProjectInstructionsDiscovery>,
    /// Present once the root lookup established which directories it covers.
    pub(crate) nested_scope: Option<NestedScope>,
    pub(super) complete: bool,
}

pub(super) struct EnvironmentProjectInstructionsDiscovery {
    pub(super) environment_id: String,
    pub(super) cwd: PathUri,
    pub(super) filesystem: Arc<dyn ExecutorFileSystem>,
    pub(super) result: io::Result<Vec<ProjectDocCandidate>>,
}

/// The directories from the project root down to `cwd`, never empty.
async fn covered_directories(
    config: &Config,
    cwd: &AbsolutePathBuf,
    fs: &dyn ExecutorFileSystem,
    project_root_markers: &[String],
) -> io::Result<Vec<AbsolutePathBuf>> {
    let metrics = codex_otel::global();
    covered_directories_with_metrics(
        config,
        cwd,
        fs,
        project_root_markers,
        metrics.as_ref(),
    )
    .await
}

async fn covered_directories_with_metrics(
    config: &Config,
    cwd: &AbsolutePathBuf,
    fs: &dyn ExecutorFileSystem,
    project_root_markers: &[String],
    metrics: Option<&MetricsClient>,
) -> io::Result<Vec<AbsolutePathBuf>> {
    let reuse = match config.config_layer_stack.project_discovery() {
        None => ProjectDiscoveryReuse::Miss(DiscoveryOutcome::ContextUnavailable),
        Some(discovery) if !discovery.matches_cwd(cwd) => {
            ProjectDiscoveryReuse::Miss(DiscoveryOutcome::CwdMismatch)
        }
        Some(discovery) if discovery.project_root_markers() != project_root_markers => {
            ProjectDiscoveryReuse::Miss(DiscoveryOutcome::MarkersMismatch)
        }
        Some(discovery) => ProjectDiscoveryReuse::Hit(discovery.project_root().clone()),
    };
    // Configuration evidence has a different lifetime from project-file scope.
    // Revalidate the bounded lexical ancestor chain, including nearer markers.
    let project_root = find_nearest_native_ancestor_with_markers(
        fs,
        cwd,
        project_root_markers.to_vec(),
        FindUpErrorPolicy::Propagate,
    )
    .await?;
    let outcome = match reuse {
        ProjectDiscoveryReuse::Hit(root) if project_root.as_ref() == Some(&root) => DiscoveryOutcome::Matched,
        ProjectDiscoveryReuse::Hit(_) => DiscoveryOutcome::BoundaryChanged,
        ProjectDiscoveryReuse::Miss(reason) => reason,
    };
    DiscoveryConsumer::AgentsMd.record(metrics, outcome);
    Ok(if let Some(root) = project_root {
        let mut dirs = Vec::new();
        let mut cursor = cwd.clone();
        loop {
            dirs.push(cursor.clone());
            if cursor == root {
                break;
            }
            let Some(parent) = cursor.parent() else {
                break;
            };
            cursor = parent;
        }
        dirs.reverse();
        dirs
    } else {
        vec![cwd.clone()]
    })
}

pub(super) fn owned_candidate_filenames(config: &Config) -> Vec<String> {
    project_doc_candidate_filenames(config)
        .into_iter()
        .map(str::to_owned)
        .collect()
}

/// The first existing candidate of one directory, in filename order.
pub(super) async fn find_candidate(
    fs: &dyn ExecutorFileSystem,
    candidate_filenames: &[String],
    directory: &AbsolutePathBuf,
) -> io::Result<Option<ProjectDocCandidate>> {
    for name in candidate_filenames {
        if name.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "AGENTS.md candidate path contains a null character",
            ));
        }
        let candidate = AbsolutePathBuf::try_resolve_literal_path_against_base(name, directory)?;
        let candidate = PathUri::from_abs_path(&candidate);
        match fs.get_metadata(&candidate).await {
            Ok(metadata) if metadata.is_file => {
                return Ok(Some(ProjectDocCandidate {
                    path: candidate,
                    size: metadata.size,
                    lookup_directory: Some(directory.clone()),
                }));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(None)
}

pub(super) async fn find_candidates(
    fs: &dyn ExecutorFileSystem,
    candidate_filenames: &[String],
    directories: &[AbsolutePathBuf],
) -> io::Result<Vec<ProjectDocCandidate>> {
    let directory_searches = directories
        .iter()
        .map(|directory| find_candidate(fs, candidate_filenames, directory))
        .collect::<Vec<_>>();
    // Directories can be probed independently. `buffered` keeps results in root-to-cwd order,
    // while each directory still checks override/default/fallback filenames sequentially.
    let mut directory_searches =
        futures::stream::iter(directory_searches).buffered(MAX_CONCURRENT_DIRECTORY_SEARCHES);
    let mut found = Vec::new();
    while let Some(path) = directory_searches.next().await {
        if let Some(path) = path? {
            found.push(path);
        }
    }
    Ok(found)
}

pub(crate) fn effective_project_root_markers(config: &Config) -> Vec<String> {
    match config.config_layer_stack.non_project_root_markers() {
        Ok(markers) => markers,
        Err(err) => {
            tracing::warn!(target: super::LOG_TARGET, "invalid project_root_markers: {err}");
            default_project_root_markers()
        }
    }
}

pub fn project_doc_candidate_filenames(config: &Config) -> Vec<&str> {
    let mut names: Vec<&str> = Vec::with_capacity(2 + config.project_doc_fallback_filenames.len());
    names.push(LOCAL_AGENTS_MD_FILENAME);
    names.push(DEFAULT_AGENTS_MD_FILENAME);
    for candidate in &config.project_doc_fallback_filenames {
        let candidate = candidate.as_str();
        if candidate.is_empty() {
            continue;
        }
        if !names.contains(&candidate) {
            names.push(candidate);
        }
    }
    names
}

fn make_nested_scope(
    environment: &TurnEnvironment,
    filesystem: Arc<dyn ExecutorFileSystem>,
    root: &AbsolutePathBuf,
) -> NestedScope {
    NestedScope {
        owner: super::nested::NestedOwner::capture(environment),
        cwd: environment.cwd().clone(),
        root: root.clone(),
        filesystem,
    }
}

pub(super) async fn rediscover_nested_scope(
    config: &Config,
    environment: &TurnEnvironment,
    project_root_markers: &[String],
) -> io::Result<NestedScope> {
    let filesystem = environment.environment.get_filesystem();
    let covered = covered_directories(
        config,
        environment.native_cwd(),
        filesystem.as_ref(),
        project_root_markers,
    )
    .await?;
    Ok(make_nested_scope(environment, filesystem, &covered[0]))
}

pub(crate) async fn discover_project_instructions_with_markers(
    config: Arc<Config>,
    environments: &TurnEnvironmentSnapshot,
    project_root_markers: &[String],
) -> ProjectInstructionsDiscovery {
    if config.project_doc_max_bytes == 0 {
        return ProjectInstructionsDiscovery {
            workspace: None,
            nested_scope: None,
            complete: true,
        };
    }

    let complete = environments.starting().is_none();
    let mut nested_scope = None;
    let workspace = if let Some(environment) = environments.primary() {
        let filesystem = environment.environment.get_filesystem();
        // Discover only applicable ancestors. Optional descendant inventories
        // must not spawn a repository walk at every sampling boundary; nested
        // guidance looks up only the directories the session touched.
        let covered = covered_directories(
            config.as_ref(),
            environment.native_cwd(),
            filesystem.as_ref(),
            project_root_markers,
        )
        .await;
        nested_scope = covered
            .as_ref()
            .ok()
            .map(|covered| make_nested_scope(environment, Arc::clone(&filesystem), &covered[0]));
        let result = match covered {
            Ok(covered) => {
                let names = owned_candidate_filenames(config.as_ref());
                find_candidates(filesystem.as_ref(), &names, &covered).await
            }
            Err(error) => Err(error),
        };
        Some(EnvironmentProjectInstructionsDiscovery {
            environment_id: environment.environment_id.clone(),
            cwd: environment.cwd().clone(),
            filesystem,
            result,
        })
    } else {
        None
    };

    ProjectInstructionsDiscovery {
        workspace,
        nested_scope,
        complete,
    }
}
