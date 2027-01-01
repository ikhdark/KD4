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
const PUBLISH_PARTIAL_RESULT: &str = "Publish immutable, versioned PROVISIONAL evidence for your active bound attempt without ending the assignment. \
    Supply expected_version=0 initially, then the last worker publication version for this attempt, never a host checkpoint; \
    conflicting publications are rejected and an identical immediate retry is idempotent. \
    Copy actual intermediate evidence into result.evidence (not merely a worker-private artifact pointer), preserve source identities/hashes and limitations. \
    For a patch that could not land, a locator is enough: your thread ID, the artifact_id and its byte range, which root can open. \
    Source declarations are not host-verified acquisition or freshness proof. \
    The full result JSON is limited to 64 KiB. \
    Publishing alone notifies the root only while it waits without targets. If you then wait for a message and the root has not read your latest publication, \
    its next request names you, the summary and the call that reads it, once per publication. So put what you need from the root in result.summary. \
    A publication is not an accepted deliverable, a sealed receipt or terminal completion. \
    The root retrieves it through agent_task/partial_result and independently evaluates it; \
    final receipt/completion workflows are unchanged.";
const PUBLISH_EXPECTED_VERSION: &str =
    "Latest worker version for this attempt, or 0 before the first worker publication even if host checkpoints exist.";
const PARTIAL_SUMMARY: &str = "Nonempty intermediate-result summary.";
const PARTIAL_EVIDENCE: &str =
    "Nonempty self-contained evidence copied into shared task storage. Private references alone are insufficient, except the locator of a patch that could not land.";
const PARTIAL_SOURCE_IDENTITY: &str = "Exact source path/revision or immutable evidence identity.";
const PARTIAL_SOURCE_HASH: &str = concat!(
    "For a workspace file read in Code Mode this turn, use its displayed source_sha256 prefix (12–63 hex digits) with identity set to its path under cwd. ",
    "Resolves only unambiguous, non-invalidated recorded bytes. ",
    "Otherwise give all 64 hex digits identifying the reported source bytes.",
);
const PARTIAL_SOURCES: &str = "1-128 worker-declared source identities; retain original hashes.";
const PARTIAL_LIMITATIONS: &str =
    "Explicit limitations and unverified portions; use [] only when none are known.";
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
    shares_workspace = true
);
define_handler!(GetAgentPartialResultHandler, GET_TOOL, get_spec, get, true);

// A valid canonical artifact is not proof the parent acquired these
// reports. Check the direct spill threshold as well as the history policy.
async fn reports_fit(output: &(dyn ToolOutput + Sync), invocation: &ToolInvocation) -> bool {
    if matches!(invocation.source, crate::tools::context::ToolCallSource::CodeMode { .. }) {
        return true;
    }
    let limit = crate::tools::context::direct_projection_limit(invocation).await;
    if let Some(metadata) = output.projection_metadata()
        && codex_utils_string::approx_token_count_exceeds(&metadata.spillable_text.join("\n"), limit)
    {
        return false;
    }
    crate::tools::context::ensure_exact_model_delivery(output, invocation).is_ok()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishArgs {
    expected_version: u32,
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
    source_hashes::expand(
        &session,
        &step_context,
        binding.thread_id.as_deref(),
        &mut args.result.sources,
    )
    .await?;
    let result = store
        .publish_agent_partial_result(
            binding.root_session_id,
            binding.attempt_id,
            args.expected_version,
            args.result,
        )
        .await
        // Draft validation and version refusals occur before any write.
        .map_err(|error| assignment_refusal(PUBLISH_TOOL, PARTIAL_VALIDATION, error))?;
    coordinator.record_publication(&result);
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
    let assignment_id = parse_assignment_id(GET_TOOL, &args.assignment_id)?;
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
    // Even a clipped result with its recovery answers the worker's call for attention. Complete
    // delivery, recorded below, is a stricter fact.
    if let Some(result) = &response.partial_result
        && !invocation.step_context.turn.session_source.is_non_root_agent()
        && !invocation.cancellation_token.is_cancelled()
    {
        coordinator.record_root_read(result);
    }
    if let Some(result) = &response.partial_result
        && reports_fit(&response, &invocation).await
    {
        record_result_consumption(&invocation, &store, &root, std::slice::from_ref(result)).await;
    }
    Ok(boxed_tool_output(response))
}

// The native tool acquisition itself is the consumer boundary (including
// nested Code Mode calls). Never acknowledge an absent, unauthorized,
// truncated direct response, or a call already cancelled before acquisition.
async fn record_result_consumption(
    invocation: &ToolInvocation,
    store: &codex_agent_task_store::LocalAgentTaskStore,
    root: &str,
    results: &[AgentPartialResult],
) {
    let consuming_agent_path = invocation.step_context.turn.session_source
        .get_agent_path()
        .unwrap_or_else(AgentPath::root)
        .to_string();
    tokio::select! {
        biased;
        _ = invocation.cancellation_token.cancelled() => {}
        result = store.record_partial_result_consumption(root, &consuming_agent_path, results) => {
            if let Err(error) = result {
                tracing::warn!(%error, "could not retain partial-result consumption; wake remains deliverable");
            }
        }
    }
}

fn publish_spec() -> ToolSpec {
    function_spec(
        PUBLISH_TOOL,
        PUBLISH_PARTIAL_RESULT,
        object_schema([
            ("expected_version", JsonSchema::integer(Some(PUBLISH_EXPECTED_VERSION.into()))),
            ("result", object_schema([
                ("summary", JsonSchema::string(Some(PARTIAL_SUMMARY.into()))),
                ("evidence", JsonSchema::string(Some(PARTIAL_EVIDENCE.into()))),
                ("sources", JsonSchema::array(object_schema([
                    ("identity", JsonSchema::string(Some(PARTIAL_SOURCE_IDENTITY.into()))),
                    ("sha256", JsonSchema::string(Some(PARTIAL_SOURCE_HASH.into()))),
                ], &["identity", "sha256"]), Some(PARTIAL_SOURCES.into()))),
                ("limitations", string_array_schema(PARTIAL_LIMITATIONS)),
            ], &["summary", "evidence", "sources", "limitations"])),
        ], &["expected_version", "result"]),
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
