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
//! 2.  Select the first file in each directory: AGENTS.override.md, AGENTS.md,
//!     then configured fallbacks. Allocate space nearest-first and render the
//!     retained entries in project-root-to-cwd order.
//! 3.  We do **not** walk past the project root.

mod budget;
mod stable_context;
mod loading;
mod accepted_sources;
mod discovery;
mod nested;
mod nested_patch;
mod omission_recovery;
mod retained_text;

pub(crate) use crate::agents_md::discovery::discover_project_instructions_with_markers;
pub(crate) use loading::load_project_instructions_with_fallback;
pub(crate) use nested::NestedGuidance;
pub(crate) use nested::NestedObservation;

use budget::aggregate_project_doc_omission_notice;
use budget::project_doc_rendered_max_bytes;
use budget::read_project_doc;
use budget::render_project_docs;
use budget::truncate_project_doc_to_budget;

use crate::config::Config;
use crate::context::UserInstructions as ContextUserInstructions;
use codex_exec_server::ExecutorFileSystem;
use codex_extension_api::UserInstructions;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use futures::StreamExt;
use serde::Deserialize;
use serde::Serialize;
pub use discovery::DEFAULT_AGENTS_MD_FILENAME;
pub use discovery::LOCAL_AGENTS_MD_FILENAME;
pub use discovery::project_doc_candidate_filenames;
pub(crate) use discovery::ProjectInstructionsDiscovery;
pub(crate) use discovery::effective_project_root_markers;
pub(crate) use omission_recovery::ProjectDocOmissionRecovery;
pub(crate) use omission_recovery::unread_sources_notice;
use accepted_sources::PROJECT_DOC_AGGREGATE_NOTICE_RESERVE_BYTES;
use discovery::EnvironmentProjectInstructionsDiscovery;
use discovery::ProjectDocCandidate;
use omission_recovery::ProjectDocOmission;
use omission_recovery::RECOVERY_PREFIX;
use omission_recovery::RECOVERY_UNAVAILABLE;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

/// When both user and project AGENTS.md docs are present, they will be
/// concatenated with the following separator.
const AGENTS_MD_SEPARATOR: &str = "\n\n--- project-doc ---\n\n";
const INSTRUCTION_ENTRY_SEPARATOR: &str = "\n\n";
const PROJECT_DOC_OMISSION_PREFIX: &str = "Project docs omitted:";

fn project_instruction_source_header(source_path: &PathUri) -> String {
    format!(
        "## AGENTS.md instructions from {}\n\n",
        source_path.inferred_native_path_string()
    )
}

pub(crate) struct ProjectInstructionsLoad {
    pub(crate) loaded: Option<LoadedAgentsMd>,
    pub(crate) complete: bool,
    pub(crate) retained_sources: Vec<RetainedProjectDoc>,
    pub(crate) unread_sources: Vec<ProjectDocOmission>,
}

pub(crate) use codex_conversation::instruction_snapshot::AgentsMdFreshness;

struct EnvironmentProjectInstructions {
    loaded: Option<LoadedAgentsMd>,
    retained_sources: Vec<RetainedProjectDoc>,
    omitted_documents: Vec<ProjectDocOmission>,
}

struct LoadedProjectDoc {
    candidate: ProjectDocCandidate,
    read: ProjectDocRead,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct ProjectDocRead {
    #[serde(with = "retained_text")]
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

pub(crate) fn nonempty_user_instructions(
    instructions: Option<UserInstructions>,
) -> Option<UserInstructions> {
    instructions.filter(|instructions| !instructions.text.trim().is_empty())
}

impl LoadedAgentsMd {

    /// Creates loaded instructions containing one user-level AGENTS.md entry.
    pub fn new_user(contents: String, path: AbsolutePathBuf) -> Self {
        Self::from_user_instructions(Some(UserInstructions {
            text: contents,
            source: path,
        }))
    }

    fn from_user_instructions(user_instructions: Option<UserInstructions>) -> Self {
        Self {
            user_instructions: nonempty_user_instructions(user_instructions),
            ..Self::default()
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
