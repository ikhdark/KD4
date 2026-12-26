//! Nonterminal evidence uses the task store, not ancestor progress mail or a
//! worker-private artifact. Reads retain the existing team boundary.

mod grouping;
mod source_hashes;
mod status_reconstruction;

use super::*;
use crate::agent::control::completion::Acceptance;
use codex_agent_task_store::AgentPartialResult;
use codex_agent_task_store::PartialResultDraft;
use grouping::group;
use grouping::group_spec;
use status_reconstruction::ReconstructedStatuses;
use status_reconstruction::may_contain_status_publication;
use status_reconstruction::reconstruct_statuses;
use status_reconstruction::status_recovery_error;

const PUBLISH_TOOL: &str = "publish_agent_partial_result";
const PARTIAL_VALIDATION: &str = "partial_result_validation";
const GET_TOOL: &str = "get_agent_partial_result";
const GROUP_TOOL: &str = "group_agent_findings";
const PUBLISH_PARTIAL_RESULT: &str = "Publish immutable, versioned PROVISIONAL evidence for your active bound attempt without ending the assignment. \
    Supply expected_version=0 initially, then the last worker publication version for this attempt, never a host checkpoint; \
    conflicting publications are rejected and an identical immediate retry is idempotent. \
    Copy actual intermediate evidence into result.evidence (not merely a worker-private artifact pointer), preserve source identities/hashes and limitations. \
    Source declarations are not host-verified acquisition or freshness proof. \
    The full result JSON is limited to 64 KiB. \
    Publication produces a task wake observation, not ancestor progress mail, accepted deliverables, a sealed receipt or terminal completion. \
    The parent retrieves it through agent_task/partial_result and independently evaluates it; \
    final receipt/completion workflows are unchanged.";
const PUBLISH_EXPECTED_VERSION: &str =
    "Latest worker version for this attempt, or 0 before the first worker publication even if host checkpoints exist.";
const PARTIAL_SUMMARY: &str = "Nonempty intermediate-result summary.";
const PARTIAL_EVIDENCE: &str =
    "Nonempty self-contained evidence copied into shared task storage. Private references alone are insufficient.";
const PARTIAL_SOURCE_IDENTITY: &str = "Exact source path/revision or immutable evidence identity.";
const PARTIAL_SOURCE_HASH: &str = concat!(
    "For a workspace file read in Code Mode this turn, use its displayed source_sha256 prefix (12–63 hex digits) with identity set to its path under cwd. ",
    "Resolves only unambiguous, non-invalidated recorded bytes. ",
    "Otherwise give all 64 hex digits identifying the reported source bytes.",
);
const PARTIAL_SOURCES: &str = "1-128 worker-declared source identities; retain original hashes.";
const PARTIAL_LIMITATIONS: &str =
    "Explicit limitations and unverified portions; use [] only when none are known.";
const FINDING_ID: &str = "Original finding ID; unique within this report.";
const FINDING_LOCATIONS: &str = "All original locations; nonempty.";
const FINDING_OCCURRENCES: &str =
    "Positive original reported count; never infer unique-defect count.";
const FINDING_EVIDENCE: &str =
    "All distinct original evidence, not only a representative; nonempty.";
const PARTIAL_FINDINGS: &str =
    "Optional structured findings for lossless agent_task/group_findings. Uncertain overlap must retain separate occurrences.";
const PARTIAL_ATTEMPT_ID: &str =
    "Optional exact producer attempt; omitted selects the current attempt.";
const PARTIAL_VERSION: &str =
    "Optional exact version (>=1); omitted prefers the latest worker publication over host checkpoints.";

pub(crate) struct PublishAgentPartialResultHandler;
pub(crate) struct GetAgentPartialResultHandler;
pub(crate) struct GroupAgentFindingsHandler;

define_handler!(
    PublishAgentPartialResultHandler,
    PUBLISH_TOOL,
    publish_spec,
    publish,
    false
);
define_handler!(GetAgentPartialResultHandler, GET_TOOL, get_spec, get, true);
define_handler!(GroupAgentFindingsHandler, GROUP_TOOL, group_spec, group, true);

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
    #[serde(default)]
    reconstruct_statuses: bool,
}

#[derive(Serialize)]
struct PartialResultOutput {
    partial_result: Option<AgentPartialResult>,
    acceptance: Acceptance,
    completes_assignment: bool,
    retrieval: JsonValue,
    #[serde(skip_serializing_if = "Option::is_none")]
    reconstructed_statuses: Option<ReconstructedStatuses>,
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

fn output(
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
    result: Option<AgentPartialResult>,
    request: Option<&GetArgs>,
) -> PartialResultOutput {
    let mut arguments = json!({"assignment_id": assignment_id, "attempt_id": attempt_id});
    if let Some(version) = result.as_ref().map(|row| row.version)
        .or_else(|| request.and_then(|request| request.version))
    {
        arguments["version"] = json!(version);
    }
    if request.is_some_and(|args| args.reconstruct_statuses) {
        arguments["reconstruct_statuses"] = json!(true);
    }
    let retrieval = json!({
        "tool": "agent_task",
        "arguments": {"operation": "partial_result", "arguments": arguments},
    });
    PartialResultOutput {
        partial_result: result,
        acceptance: Acceptance::NotEvaluated,
        completes_assignment: false,
        retrieval,
        reconstructed_statuses: None,
    }
}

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
            FunctionCallError::RespondToModel(format!(
                "{PUBLISH_TOOL}: caller has no bound assignment"
            ))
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
    Ok(boxed_tool_output(output(
        binding.assignment_id,
        result.attempt_id,
        Some(result),
        None,
    )))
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
    if args.reconstruct_statuses && (attempt_id.is_none() || args.version != Some(2)) {
        return Err(status_recovery_error("supply an exact attempt_id and version 2"));
    }
    let store = coordinator.store().ok_or_else(|| task_store_unavailable(GET_TOOL))?;
    let root = coordinator.root_session_id().ok_or_else(|| task_store_unavailable(GET_TOOL))?;
    // Authorize and resolve the selected attempt in the partial store's snapshot.
    // Current receipt, capsule and gate availability do not gate provisional reads.
    let (observed_attempt, result) = store
        .get_agent_partial_result(&root, assignment_id, attempt_id, args.version)
        .await
        .map_err(|error| task_store_error(GET_TOOL, error))?;
    let mut response = output(assignment_id, observed_attempt, result, Some(&args));
    if let Some(next) = &response.partial_result {
        if args.reconstruct_statuses || may_contain_status_publication(next) {
            let base = store
                .get_agent_partial_result(&root, assignment_id, Some(next.attempt_id), Some(1))
                .await;
            let base = match base {
                Ok((_, base)) => base,
                Err(error) if args.reconstruct_statuses => {
                    return Err(task_store_error(GET_TOOL, error));
                }
                Err(_) => None,
            };
            let reconstruction = base
                .as_ref()
                .ok_or("version 1 is unavailable")
                .and_then(|base| reconstruct_statuses(base, next));
            // Generic partial evidence is not a status contract. Do not let
            // automatic enrichment prevent exact delivery of the raw report.
            response.reconstructed_statuses = if args.reconstruct_statuses {
                Some(reconstruction.map_err(status_recovery_error)?)
            } else {
                reconstruction.ok()
            };
            if !args.reconstruct_statuses
                && response.reconstructed_statuses.is_some()
                && !reports_fit(&response, &invocation).await
            {
                response.reconstructed_statuses = None;
            }
        }
    } else if args.reconstruct_statuses {
        return Err(status_recovery_error("version 2 is unavailable"));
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
                ("findings", JsonSchema::array(object_schema([
                    ("id", JsonSchema::string(Some(FINDING_ID.into()))),
                    ("defect", JsonSchema::string(None)),
                    ("trigger", JsonSchema::string(None)),
                    ("remedy", JsonSchema::string(None)),
                    ("locations", string_array_schema(FINDING_LOCATIONS)),
                    ("occurrence_count", JsonSchema::integer(Some(FINDING_OCCURRENCES.into()))),
                    ("evidence", string_array_schema(FINDING_EVIDENCE)),
                ], &["id", "defect", "trigger", "remedy", "locations", "occurrence_count", "evidence"]), Some(PARTIAL_FINDINGS.into()))),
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
const RECONSTRUCT_STATUSES: &str = concat!(
    "Require reconstructed_statuses for an exact attempt_id and version 2, or an explicit refusal. ",
    "Without it they are included when the version-1 baseline is valid and the result fits.",
);

fn get_spec() -> ToolSpec {
    function_spec(
        GET_TOOL,
        GET_PARTIAL_RESULT,
        object_schema([
            ("assignment_id", assignment_id_schema()),
            ("attempt_id", JsonSchema::string(Some(PARTIAL_ATTEMPT_ID.into()))),
            ("version", JsonSchema::integer(Some(PARTIAL_VERSION.into()))),
            ("reconstruct_statuses", JsonSchema::boolean(Some(RECONSTRUCT_STATUSES.into()))),
        ], &["assignment_id"]),
    )
}
