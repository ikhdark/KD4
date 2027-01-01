//! Owns which source a read_file request is served from.

use codex_tool_artifacts::source::encoding::DecodedSource;
use codex_tools::JsonToolOutput;

use crate::FunctionCallError;
use crate::tool_history::SourceInspectionOrigin;
use crate::tools::context::ToolInvocation;

use super::arguments::ReadFileArgs;
use super::environment::read_environment_file;
use super::historical;
use super::locators;

/// Who holds the bytes of a source.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SourceOwner {
    Workspace,
    HostContext,
}

impl SourceOwner {
    /// Recorded with each read as its environment.
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Workspace => codex_protocol::items::LOCAL_ENVIRONMENT_ID,
            Self::HostContext => "host-context",
        }
    }
}

pub(super) struct SourceSnapshot {
    pub(super) contents: String,
    pub(super) resolved_path: String,
    pub(super) owner: SourceOwner,
    pub(super) canonical_uri: String,
}

pub(super) enum EnvironmentFileRead {
    Snapshot(SourceSnapshot),
    Ranges(JsonToolOutput),
}

/// Why another file than the named one, which does not exist, was read.
#[derive(serde::Serialize)]
#[serde(untagged)]
pub(super) enum Substitution {
    RustModule(codex_command_analysis::command_search::RustModuleResolution),
    SameName { only_file_found_with_this_name: bool },
}

/// Where the bytes of one read came from and how they were reached.
pub(super) struct ReadOrigin {
    pub(super) resolved_path: String,
    pub(super) owner: SourceOwner,
    pub(super) canonical_uri: String,
    pub(super) git_source: Option<serde_json::Value>,
    pub(super) decoded_source: Option<DecodedSource>,
    pub(super) module_resolution: Option<Substitution>,
}

pub(super) struct AcquiredSource {
    pub(super) contents: String,
    pub(super) origin: ReadOrigin,
    pub(super) source_inspection: Option<SourceInspectionOrigin>,
    pub(super) inspection_proof_error: Option<String>,
}

pub(super) enum Acquisition {
    Source(Box<AcquiredSource>),
    /// A revision-bound range read is already a complete reply.
    Ranges(Box<JsonToolOutput>),
}

pub(super) async fn acquire_source(
    invocation: &ToolInvocation,
    args: &mut ReadFileArgs,
) -> Result<Acquisition, FunctionCallError> {
    let mut source_inspection = None;
    let mut inspection_proof_error = None;
    let mut git_source = None;
    let mut decoded_source = None;
    let mut module_resolution = None;
    let snapshot = if let Some(revision) = &args.revision {
        let (snapshot, source) = historical::read_revision(invocation, args, revision).await?;
        git_source = Some(source);
        snapshot
    } else if args.path
        == crate::turn_diff_tracker::TURN_DIFF_LOCATOR
    {
        locators::read_turn_diff(invocation, args).await?
    } else if let Some(snapshot) = locators::read_host_locator(invocation, args).await? {
        snapshot
    } else {
        match read_environment_file(invocation, args, &mut source_inspection, &mut inspection_proof_error, &mut decoded_source, &mut module_resolution).await? {
            EnvironmentFileRead::Snapshot(snapshot) => snapshot,
            EnvironmentFileRead::Ranges(output) => return Ok(Acquisition::Ranges(Box::new(output))),
        }
    };
    let SourceSnapshot { contents, resolved_path, owner, canonical_uri } = snapshot;
    Ok(Acquisition::Source(Box::new(AcquiredSource {
        contents,
        origin: ReadOrigin {
            resolved_path,
            owner,
            canonical_uri,
            git_source,
            decoded_source,
            module_resolution,
        },
        source_inspection,
        inspection_proof_error,
    })))
}
