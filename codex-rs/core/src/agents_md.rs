//! AGENTS.md discovery and user instruction assembly.
//!
//! Project-level documentation is primarily stored in files named `AGENTS.md`.
//! Additional fallback filenames can be configured via `project_doc_fallback_filenames`.
//! We include the concatenation of all files found along the path from the
//! project root to the current working directory as follows:
//!
//! 1.  Determine the project root by walking upwards from the current working
//!     directory until a configured `project_root_markers` entry is found.
//!     When `project_root_markers` is unset, the default marker list is used
//!     (`.git`). If no marker is found, only the current working directory is
//!     considered. An empty marker list disables parent traversal.
//! 2.  Collect every `AGENTS.md` found from the project root down to the
//!     current working directory (inclusive) and concatenate their contents in
//!     that order.
//! 3.  We do **not** walk past the project root.

mod budget;
mod stable_context;
mod loading;

pub(crate) use loading::discover_project_instructions_with_markers;
pub(crate) use loading::load_project_instructions_with_fallback;

use budget::aggregate_project_doc_omission_notice;
use budget::project_doc_omission_notice;
use budget::project_doc_rendered_max_bytes;
use budget::read_project_doc;
use budget::render_project_docs;
use budget::truncate_project_doc_to_budget;

use crate::config::Config;
use crate::context::UserInstructions as ContextUserInstructions;
use codex_config::default_project_root_markers;
use codex_exec_server::ExecutorFileSystem;
use codex_extension_api::UserInstructions;
use codex_file_system::FindUpErrorPolicy;
use codex_file_system::find_nearest_native_ancestor_with_markers;
use codex_otel::MetricsClient;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use futures::StreamExt;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::io;
use std::sync::Arc;

/// Default filename scanned for AGENTS.md instructions.
pub const DEFAULT_AGENTS_MD_FILENAME: &str = "AGENTS.md";
/// Preferred local override for AGENTS.md instructions.
pub const LOCAL_AGENTS_MD_FILENAME: &str = "AGENTS.override.md";

/// When both user and project AGENTS.md docs are present, they will be
/// concatenated with the following separator.
const AGENTS_MD_SEPARATOR: &str = "\n\n--- project-doc ---\n\n";
const MAX_CONCURRENT_DIRECTORY_SEARCHES: usize = 8;
const PROJECT_DOC_AGGREGATE_NOTICE_RESERVE_BYTES: usize = 1024;
const PROJECT_DOC_OMISSION_PREFIX: &str = "Project docs omitted:";
const RECOVERY_PREFIX: &str = "\nRecover omitted paths with read_tool_output:";
const RECOVERY_UNAVAILABLE: &str = "\nPath manifest recovery unavailable; inspect the named environments before relying on omitted instructions.";

fn project_instruction_source_header(source_path: &PathUri) -> String {
    format!(
        "## AGENTS.md instructions from {}\n\n",
        source_path.inferred_native_path_string()
    )
}

enum ProjectDiscoveryReuse {
    Hit(AbsolutePathBuf),
    Miss(&'static str),
}

pub(crate) struct ProjectInstructionsLoad {
    pub(crate) loaded: Option<LoadedAgentsMd>,
    pub(crate) complete: bool,
    pub(crate) retained_sources: Vec<RetainedProjectDoc>,
}

pub(crate) use codex_conversation::instruction_snapshot::AgentsMdFreshness;

struct EnvironmentProjectInstructions {
    loaded: Option<LoadedAgentsMd>,
    retained_sources: Vec<RetainedProjectDoc>,
    omitted_documents: Vec<ProjectDocOmission>,
}

#[derive(Clone, Debug, Serialize)]
struct ProjectDocOmission {
    environment_id: String,
    cwd: String,
    path: String,
    source_bytes: u64,
}

impl ProjectDocOmission {
    fn new(environment_id: &str, cwd: &PathUri, path: &PathUri, source_bytes: u64) -> Self {
        Self {
            environment_id: environment_id.to_owned(),
            cwd: cwd.inferred_native_path_string(),
            path: path.inferred_native_path_string(),
            source_bytes,
        }
    }
}

/// Reuse the existing artifact owner only when the exact path list overflows.
/// The refresh gate serializes callers; the cache avoids rewriting an unchanged
/// manifest (and changing prompt identity) at every sampling boundary.
pub(crate) struct ProjectDocOmissionRecovery {
    thread_id: String,
    cached: Arc<tokio::sync::Mutex<Option<ProjectDocManifestReceipt>>>,
}

struct ProjectDocManifestReceipt {
    home: std::path::PathBuf,
    hash: String,
    bytes: u64,
    artifact_id: String,
    notice: String,
}

impl ProjectDocOmissionRecovery {
    async fn receipt_available(thread_id: &str, receipt: &ProjectDocManifestReceipt) -> bool {
        let Ok(bytes) = crate::tools::command_output_artifact::read_complete_canonical_snapshot(
            &receipt.home,
            thread_id,
            &receipt.artifact_id,
            usize::try_from(receipt.bytes).unwrap_or(usize::MAX),
        )
        .await
        else {
            return false;
        };
        bytes.len() as u64 == receipt.bytes && hex::encode(Sha256::digest(&bytes)) == receipt.hash
    }

    /// A publication may finish after the refresh that requested it was cancelled.
    /// Return the exact verified notice, not a verdict about some other cached body.
    pub(crate) async fn verified_manifest_notice(owner: Option<&Self>) -> Option<String> {
        let owner = owner?;
        let cached = Arc::clone(&owner.cached).try_lock_owned().ok()?;
        cached.as_ref()?;
        let thread_id = owner.thread_id.clone();
        // Keep the existing cache lock with the I/O owner through an observer
        // timeout. Stalled storage must not block cached consumers forever or
        // allow subsequent consumers to start duplicate validation reads.
        let validation = tokio::spawn(async move {
            let receipt = cached.as_ref()?;
            Self::receipt_available(&thread_id, receipt)
                .await
                .then(|| receipt.notice.clone())
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), validation)
            .await
            .ok()?
            .ok()?
    }

    pub(crate) fn new(thread_id: String) -> Self {
        Self {
            thread_id,
            cached: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }

    async fn notice(&self, config: &Config, documents: &[ProjectDocOmission]) -> String {
        let (notice, overflow) = project_doc_omission_notice(documents, "");
        if !overflow {
            return notice;
        }
        let canonical =
            codex_tools::CanonicalToolResult::json(serde_json::json!({"documents":documents}));
        // Serialize omission artifact publication so concurrent notices reuse
        // one recoverable manifest identity. The owned guard moves into the
        // publication task: a cancelled caller must not leave a protected
        // durable receipt that no cache entry names, so the task still records it.
        let mut cached = Arc::clone(&self.cached).lock_owned().await;
        if let Some(receipt) = cached.as_ref()
            && receipt.home == config.codex_home.as_path()
            && receipt.hash == canonical.sha256
            && Self::receipt_available(&self.thread_id, receipt).await
        {
            return receipt.notice.clone();
        }
        let home = config.codex_home.to_path_buf();
        let thread_id = self.thread_id.clone();
        let owned_documents = documents.to_vec();
        let publication = tokio::spawn(async move {
            let artifact = crate::tools::command_output_artifact::create_durable_recovery_artifact(
                home.as_path(),
                &thread_id,
                &canonical,
            )
            .await;
            let recovery = if artifact.complete {
                artifact.artifact_id().map(|id| format!(
                    "{RECOVERY_PREFIX} {}",
                    serde_json::json!({"artifact_id":id,"selectors":[{"kind":"json_pointer","pointer":"/documents"}]}),
                ))
            } else {
                None
            };
            let notice = project_doc_omission_notice(
                &owned_documents,
                recovery.as_deref().unwrap_or(RECOVERY_UNAVAILABLE),
            )
            .0;
            if recovery.is_some()
                && let Some(artifact_id) = artifact.artifact_id()
            {
                *cached = Some(ProjectDocManifestReceipt {
                    home,
                    hash: canonical.sha256,
                    bytes: canonical.exact_bytes,
                    artifact_id,
                    notice: notice.clone(),
                });
            }
            notice
        });
        publication
            .await
            .unwrap_or_else(|_| project_doc_omission_notice(documents, RECOVERY_UNAVAILABLE).0)
    }
}

struct LoadedProjectDoc {
    candidate: ProjectDocCandidate,
    read: ProjectDocRead,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct ProjectDocCandidate {
    path: PathUri,
    size: u64,
}

pub(crate) struct ProjectInstructionsDiscovery {
    workspace: Option<EnvironmentProjectInstructionsDiscovery>,
    complete: bool,
}

struct EnvironmentProjectInstructionsDiscovery {
    environment_id: String,
    cwd: PathUri,
    filesystem: Arc<dyn ExecutorFileSystem>,
    result: io::Result<Vec<ProjectDocCandidate>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct ProjectDocRead {
    retained_data: Vec<u8>,
    original_bytes: u64,
    utf8_boundary_truncation: Option<usize>,
}

/// Last accepted source bytes, separate from generated truncation/encoding notices.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct RetainedProjectDoc {
    environment_id: String,
    cwd: PathUri,
    candidate: ProjectDocCandidate,
    read: ProjectDocRead,
}

async fn agents_md_paths_with_markers(
    config: &Config,
    cwd: &AbsolutePathBuf,
    fs: &dyn ExecutorFileSystem,
    project_root_markers: &[String],
) -> io::Result<Vec<ProjectDocCandidate>> {
    let metrics = codex_otel::global();
    agents_md_paths_with_metrics_and_markers(
        config,
        cwd,
        fs,
        project_root_markers,
        metrics.as_ref(),
    )
    .await
}

async fn agents_md_paths_with_metrics_and_markers(
    config: &Config,
    cwd: &AbsolutePathBuf,
    fs: &dyn ExecutorFileSystem,
    project_root_markers: &[String],
    metrics: Option<&MetricsClient>,
) -> io::Result<Vec<ProjectDocCandidate>> {
    let reuse = match config.config_layer_stack.project_discovery() {
        None => ProjectDiscoveryReuse::Miss("context_unavailable"),
        Some(discovery) if !discovery.matches_cwd(cwd) => {
            ProjectDiscoveryReuse::Miss("cwd_mismatch")
        }
        Some(discovery) if discovery.project_root_markers() != project_root_markers => {
            ProjectDiscoveryReuse::Miss("markers_mismatch")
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
        /*sandbox*/ None,
    )
    .await?;
    match reuse {
        ProjectDiscoveryReuse::Hit(root) if project_root.as_ref() == Some(&root) => {
            record_project_discovery_reuse(metrics, "agents_md", "hit", "matched");
        }
        ProjectDiscoveryReuse::Hit(_) => {
            record_project_discovery_reuse(metrics, "agents_md", "miss", "boundary_changed");
        }
        ProjectDiscoveryReuse::Miss(reason) => {
            record_project_discovery_reuse(metrics, "agents_md", "miss", reason);
        }
    }
    let search_dirs = if let Some(root) = project_root {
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
    };
    let candidate_filenames: Arc<[String]> = project_doc_candidate_filenames(config)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let mut directory_searches = Vec::with_capacity(search_dirs.len());
    for directory in search_dirs {
        let candidate_filenames = Arc::clone(&candidate_filenames);
        directory_searches.push(async move {
            for name in candidate_filenames.iter() {
                if name.contains('\0') {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "AGENTS.md candidate path contains a null character",
                    ));
                }
                let candidate =
                    AbsolutePathBuf::try_resolve_literal_path_against_base(name, &directory)?;
                let candidate = PathUri::from_abs_path(&candidate);
                match fs.get_metadata(&candidate, /*sandbox*/ None).await {
                    Ok(metadata) if metadata.is_file => {
                        return Ok(Some(ProjectDocCandidate {
                            path: candidate,
                            size: metadata.size,
                        }));
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
            }
            Ok(None)
        });
    }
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

fn record_project_discovery_reuse(
    metrics: Option<&MetricsClient>,
    consumer: &'static str,
    result: &'static str,
    reason: &'static str,
) {
    if let Err(err) = crate::project_discovery::record_project_discovery_reuse(
        metrics, consumer, result, reason,
    ) {
        tracing::warn!("project discovery reuse metric failed: {err}");
    }
}

pub(crate) fn effective_project_root_markers(config: &Config) -> Vec<String> {
    match config.config_layer_stack.non_project_root_markers() {
        Ok(markers) => markers,
        Err(err) => {
            tracing::warn!("invalid project_root_markers: {err}");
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

/// Model-visible instructions loaded from AGENTS.md files and internal
/// guidance.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadedAgentsMd {
    /// Labels are necessary even if only one selected environment has documents.
    environment_labels_required: bool,
    /// Host-provided user instructions.
    user_instructions: Option<UserInstructions>,

    /// Ordered instructions and their provenance.
    entries: Vec<InstructionEntry>,
}

pub(crate) use codex_conversation::instruction_snapshot::RepositoryStableContextBundle;

#[derive(Serialize, Deserialize)]
struct AcceptedProjectSources {
    version: u8,
    active_cwd: PathUri,
    entries: Vec<InstructionEntry>,
    sources: Vec<RetainedProjectDoc>,
    environment_labels_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    aggregate_omission_notice: Option<String>,
}

impl LoadedAgentsMd {

    pub(crate) fn accepted_project_sources(
        &self,
        active_cwd: &PathUri,
        sources: &[RetainedProjectDoc],
    ) -> serde_json::Value {
        serde_json::to_value(AcceptedProjectSources {
            version: 1,
            active_cwd: active_cwd.clone(),
            entries: self
                .entries
                .iter()
                .filter(|entry| matches!(entry.provenance, InstructionProvenance::Project { .. }))
                .cloned()
                .collect(),
            sources: sources.to_vec(),
            environment_labels_required: self.environment_labels_required,
            aggregate_omission_notice: self.omission_notice().map(|entry| entry.contents.clone()),
        })
        .unwrap_or(serde_json::Value::Null)
    }

    pub(crate) fn restore_project_sources(
        value: &serde_json::Value,
        config: &Config,
        user_instructions: Option<UserInstructions>,
    ) -> Option<(Self, Vec<RetainedProjectDoc>)> {
        let saved: AcceptedProjectSources = serde_json::from_value(value.clone()).ok()?;
        if saved.version != 1
            || saved.active_cwd != PathUri::from_abs_path(&config.cwd)
            || saved
                .sources
                .iter()
                .map(|source| source.read.retained_data.len())
                .sum::<usize>()
                > config.project_doc_max_bytes
            || saved
                .entries
                .iter()
                .any(|entry| !matches!(entry.provenance, InstructionProvenance::Project { .. }))
        {
            return None;
        }
        let mut entries = saved.entries;
        if let Some(contents) = saved.aggregate_omission_notice
            && contents.starts_with(PROJECT_DOC_OMISSION_PREFIX)
            && ContextUserInstructions::escaped_text_len(&contents) <= PROJECT_DOC_AGGREGATE_NOTICE_RESERVE_BYTES
        {
            entries.push(InstructionEntry {
                contents,
                provenance: InstructionProvenance::Internal,
            });
        }
        // The saved notice describes omitted instructions, but it does not
        // independently prove its artifact locator still works after restart.
        let loaded = Self {
            user_instructions,
            entries,
            environment_labels_required: saved.environment_labels_required,
        }.without_unverified_omission_receipts();
        Some((loaded, saved.sources))
    }

    /// Creates loaded instructions containing one user-level AGENTS.md entry.
    pub fn new_user(contents: String, path: AbsolutePathBuf) -> Self {
        if contents.trim().is_empty() {
            return Self::default();
        }
        Self {
            environment_labels_required: false,
            user_instructions: Some(UserInstructions {
                text: contents,
                source: path,
            }),
            entries: Vec::new(),
        }
    }

    fn from_user_instructions(user_instructions: Option<UserInstructions>) -> Self {
        Self {
            environment_labels_required: false,
            user_instructions: user_instructions
                .filter(|instructions| !instructions.text.trim().is_empty()),
            entries: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.user_instructions.is_none()
            && self
                .entries
                .iter()
                .all(|entry| entry.contents.trim().is_empty())
    }

    fn omission_notice(&self) -> Option<&InstructionEntry> {
        self.entries.iter().find(|entry| entry.is_omission_notice())
    }

    pub(crate) fn has_unverified_omission_receipt(&self, verified: Option<&str>) -> bool {
        self.omission_notice().is_some_and(|entry| {
            entry.contents.contains(RECOVERY_PREFIX) && verified != Some(entry.contents.as_str())
        })
    }

    /// Cached/timeout consumers must not republish a locator whose artifact
    /// could not be verified. Only host-owned omission notices are rewritten.
    pub(crate) fn without_unverified_omission_receipts(&self) -> Self {
        let mut loaded = self.clone();
        for entry in &mut loaded.entries {
            entry.strip_omission_receipt();
        }
        loaded
    }

    /// Returns the AGENTS.md files that supplied instruction entries.
    pub fn sources(&self) -> impl Iterator<Item = PathUri> + '_ {
        self.user_instructions
            .iter()
            .map(|instructions| PathUri::from_abs_path(&instructions.source))
            .chain(
                self.entries
                    .iter()
                    .filter_map(|entry| entry.provenance.path()),
            )
    }
}

/// One model-visible instruction and its provenance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct InstructionEntry {
    /// Model-visible instruction text.
    contents: String,

    /// Origin of the instruction.
    provenance: InstructionProvenance,
}

impl InstructionEntry {
    fn is_omission_notice(&self) -> bool {
        matches!(self.provenance, InstructionProvenance::Internal)
            && self.contents.starts_with(PROJECT_DOC_OMISSION_PREFIX)
    }

    fn strip_omission_receipt(&mut self) {
        if self.is_omission_notice()
            && let Some(start) = self.contents.find(RECOVERY_PREFIX)
        {
            self.contents.truncate(start);
            self.contents.push_str(RECOVERY_UNAVAILABLE);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum InstructionProvenance {
    /// Workspace instructions discovered from project AGENTS.md files.
    Project {
        /// Exact AGENTS.md file, distinct from the environment's selected cwd.
        source_path: PathUri,
        environment_id: String,
        cwd: PathUri,
    },

    /// Instructions without a file source, including internally defined guidance.
    Internal,
}

impl InstructionProvenance {
    fn path(&self) -> Option<PathUri> {
        match self {
            Self::Project { source_path, .. } => Some(source_path.clone()),
            Self::Internal => None,
        }
    }
}
