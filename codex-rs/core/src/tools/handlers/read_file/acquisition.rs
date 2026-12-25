//! Owns which source a read_file request is served from.

use codex_tool_artifacts::source::encoding::DecodedSource;
use codex_tools::JsonToolOutput;

use crate::FunctionCallError;
use crate::tool_history::SourceInspectionOrigin;
use crate::tools::context::ToolInvocation;

use super::arguments::ReadFileArgs;
use super::environment::read_environment_file;
use super::fixture;
use super::historical;
use super::locators;

pub(super) enum EnvironmentFileRead {
    Snapshot((String, String, String, String)),
    Ranges(JsonToolOutput),
}

/// Where the bytes of one read came from and how they were reached.
pub(super) struct ReadOrigin {
    pub(super) from_fixture: bool,
    pub(super) resolved_path: String,
    pub(super) environment_id: String,
    pub(super) canonical_uri: String,
    pub(super) git_source: Option<serde_json::Value>,
    pub(super) decoded_source: Option<DecodedSource>,
    pub(super) module_resolution: Option<codex_command_analysis::command_search::RustModuleResolution>,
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
    let fixture = codex_sandboxing::retrieval_fixture();
    let mut source_inspection = None;
    let mut inspection_proof_error = None;
    let mut git_source = None;
    let mut decoded_source = None;
    let mut module_resolution = None;
    let (contents, resolved_path, environment_id, canonical_uri) = if let Some(fixture) = fixture {
        fixture::read_fixture_file(fixture, args)?
    } else if let Some(revision) = &args.revision {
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
    Ok(Acquisition::Source(Box::new(AcquiredSource {
        contents,
        origin: ReadOrigin {
            from_fixture: fixture.is_some(),
            resolved_path,
            environment_id,
            canonical_uri,
            git_source,
            decoded_source,
            module_resolution,
        },
        source_inspection,
        inspection_proof_error,
    })))
}
