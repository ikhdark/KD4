//! Nonterminal evidence uses the task store, not ancestor progress mail or a
//! worker-private artifact. Reads retain the existing team boundary.

mod source_hashes;

use super::*;
use crate::agent::control::completion::Acceptance;
use crate::agent::task_coordinator::partial_result_locator;
use codex_agent_task_store::AgentPartialResult;
use codex_agent_task_store::PartialResultDraft;
use codex_agent_task_store::PartialResultStatus;

const PUBLISH_TOOL: &str = "publish_agent_partial_result";
const PARTIAL_VALIDATION: &str = "partial_result_validation";
const GET_TOOL: &str = "get_agent_partial_result";
const PUBLISH_PARTIAL_RESULT: &str = "Give root a provisional result of your active task without ending it. \
    Root receives it with its next request, also while it waits for you. If you then wait, it is told that you wait for its answer, so put what you need from it in result.summary. \
    Copy the actual evidence into result.evidence, not only a pointer to an artifact of yours. \
    A patch that could not land is added by the host. \
    The result is limited to 64 KiB. It is neither accepted nor a receipt, and the task stays open.";
const PARTIAL_SUMMARY: &str = "What you found or need, in one or two sentences.";
const PARTIAL_EVIDENCE: &str = "The evidence itself. KD4 adds the files that you read and name here as sources.";
const PARTIAL_SOURCE_IDENTITY: &str = "Exact source path/revision or immutable evidence identity.";
const PARTIAL_SOURCE_HASH: &str = "Only for a source that KD4 did not read for you: its full SHA-256.";
const PARTIAL_SOURCES: &str = "Only sources that evidence does not name as files you read.";
const PARTIAL_LIMITATIONS: &str = "What is unverified or missing. Omit when nothing is.";
const PARTIAL_ATTEMPT_ID: &str =
    "Optional exact producer attempt; omitted selects the current attempt.";
const PARTIAL_VERSION: &str =
    "Optional exact version (>=1); omitted prefers the latest worker publication over host checkpoints.";

pub(crate) struct PublishAgentPartialResultHandler;
pub(crate) struct GetAgentPartialResultHandler;

define_handler!(
    PublishAgentPartialResultHandler,
    PUBLISH_TOOL,
    publish_spec,
    publish,
    false,
    shares_workspace = true,
    retired = "expected_version"
);
define_handler!(GetAgentPartialResultHandler, GET_TOOL, get_spec, get, true);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishArgs {
    /// KD4 numbers the publications. Workers from before an update still count them.
    #[serde(rename = "expected_version")]
    _expected_version: Option<serde::de::IgnoredAny>,
    result: PartialResultDraft,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetArgs {
    assignment_id: String,
    attempt_id: Option<String>,
    version: Option<u32>,
}

#[derive(Serialize)]
struct PartialResultOutput {
    partial_result: Option<AgentPartialResult>,
    acceptance: Acceptance,
    completes_assignment: bool,
    retrieval: JsonValue,
}

// Use the existing complete JSON retention/projection path for both direct
// and Code Mode calls. Parents acquire their own recoverable artifact on read.
impl ToolOutput for PartialResultOutput {
    json_output_methods!(GET_TOOL, Some(true));

    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        crate::tools::handlers::multi_agents_v2::json_output::tool_output_projection_metadata(self, true)
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<codex_tools::CanonicalToolResult> {
        canonical_task_json(self)
    }
}

/// What the publisher does not know yet. It wrote the rest itself, and `retrieval` returns the
/// stored publication with its full source hashes.
#[derive(Serialize)]
struct PublishedOutput {
    version: u32,
    status: PartialResultStatus,
    acceptance: Acceptance,
    completes_assignment: bool,
    retrieval: JsonValue,
}

impl_json_output!(PublishedOutput, PUBLISH_TOOL);

async fn publish(invocation: ToolInvocation) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let ToolInvocation {
        session,
        step_context,
        payload,
        ..
    } = invocation;
    let mut args: PublishArgs = parse_arguments(&function_arguments(payload)?)?;
    let coordinator = session.services.agent_control.task_coordinator();
    let binding = coordinator
        .binding_for_turn(&step_context.turn)
        .ok_or_else(|| {
            FunctionCallError::RespondToModel(super::refusal(PUBLISH_TOOL, "caller has no bound assignment"))
        })?;
    // The store checks active/current ownership and team identity atomically
    // with publication. Never retarget a stale binding to a correction attempt.
    let store = coordinator.store().ok_or_else(|| task_store_unavailable(PUBLISH_TOOL))?;
    source_hashes::complete(&session, &step_context, binding.attempt_id, &mut args.result).await;
    args.result.limitations.extend(super::refused_patches::kept(&session).await);
    let result = store
        .publish_agent_partial_result(
            binding.root_session_id.clone(),
            binding.attempt_id,
            args.result,
        )
        .await
        // Draft validation refuses before any write.
        .map_err(|error| assignment_refusal(PUBLISH_TOOL, PARTIAL_VALIDATION, error))?;
    coordinator.record_publication(&binding, &result);
    Ok(boxed_tool_output(PublishedOutput {
        version: result.version,
        status: result.status,
        acceptance: Acceptance::NotEvaluated,
        completes_assignment: false,
        retrieval: partial_result_locator(binding.assignment_id, result.attempt_id, Some(result.version)),
    }))
}

async fn get(invocation: ToolInvocation) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let args: GetArgs = parse_arguments(&function_arguments(invocation.payload.clone())?)?;
    let assignment_id = named_assignment(
        &invocation.session, &invocation.step_context.turn, GET_TOOL, &args.assignment_id,
    )?;
    let coordinator = invocation.session.services.agent_control.task_coordinator();
    let attempt_id = args
        .attempt_id
        .as_deref()
        .map(AttemptId::parse)
        .transpose()
        .map_err(|error| task_store_error(GET_TOOL, error))?;
    let store = coordinator.store().ok_or_else(|| task_store_unavailable(GET_TOOL))?;
    let root = coordinator.root_session_id().ok_or_else(|| task_store_unavailable(GET_TOOL))?;
    // Authorize and resolve the selected attempt in the partial store's snapshot.
    // Current receipt, capsule and gate availability do not gate provisional reads.
    let (observed_attempt, result) = store
        .get_agent_partial_result(&root, assignment_id, attempt_id, args.version)
        .await
        .map_err(|error| task_store_error(GET_TOOL, error))?;
    let version = result.as_ref().map(|row| row.version).or(args.version);
    let response = PartialResultOutput {
        partial_result: result,
        acceptance: Acceptance::NotEvaluated,
        completes_assignment: false,
        retrieval: partial_result_locator(assignment_id, observed_attempt, version),
    };
    // A clipped result names its own recovery, so it need not arrive a second time.
    if let Some(result) = &response.partial_result
        && !invocation.step_context.turn.session_source.is_non_root_agent()
        && !invocation.cancellation_token.is_cancelled()
    {
        coordinator.record_root_read(result);
    }
    Ok(boxed_tool_output(response))
}

fn publish_spec() -> ToolSpec {
    function_spec(
        PUBLISH_TOOL,
        PUBLISH_PARTIAL_RESULT,
        object_schema([
            ("result", object_schema([
                ("summary", JsonSchema::string(Some(PARTIAL_SUMMARY.into()))),
                ("evidence", JsonSchema::string(Some(PARTIAL_EVIDENCE.into()))),
                ("sources", JsonSchema::array(object_schema([
                    ("identity", JsonSchema::string(Some(PARTIAL_SOURCE_IDENTITY.into()))),
                    ("sha256", JsonSchema::string(Some(PARTIAL_SOURCE_HASH.into()))),
                ], &["identity"]), Some(PARTIAL_SOURCES.into()))),
                ("limitations", string_array_schema(PARTIAL_LIMITATIONS)),
            ], &["summary", "evidence"])),
        ], &["result"]),
    )
}

const GET_PARTIAL_RESULT: &str = concat!(
    "Read a worker's provisional evidence, with its source identities and limitations. ",
    "Give attempt_id and version for an exact publication. ",
    "Without attempt_id you get the current attempt; without version its latest publication (numbered from 1) or, if there is none, the latest host checkpoint (1000001 or higher), which is not worker analysis. ",
    "Null means no publication for the attempt in retrieval.arguments.arguments.attempt_id, not success. ",
    "Partial results never establish acceptance or completion.",
);
fn get_spec() -> ToolSpec {
    function_spec(
        GET_TOOL,
        GET_PARTIAL_RESULT,
        object_schema([
            ("assignment_id", assignment_id_schema()),
            ("attempt_id", JsonSchema::string(Some(PARTIAL_ATTEMPT_ID.into()))),
            ("version", JsonSchema::integer(Some(PARTIAL_VERSION.into()))),
        ], &["assignment_id"]),
    )
}
