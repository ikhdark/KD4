//! Nonterminal evidence uses the task store, not ancestor progress mail or a
//! worker-private artifact. Reads retain the existing team boundary.

mod grouping;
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
const GET_TOOL: &str = "get_agent_partial_result";
const GROUP_TOOL: &str = "group_agent_findings";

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
    result: Option<AgentPartialResult>,
    request: Option<&GetArgs>,
) -> PartialResultOutput {
    let mut arguments = json!({"assignment_id": assignment_id});
    if let Some(row) = &result {
        arguments["attempt_id"] = json!(row.attempt_id);
        arguments["version"] = json!(row.version);
    } else if let Some(request) = request {
        // A miss on a pinned lookup must not redirect recovery to the latest result.
        if let Some(attempt_id) = &request.attempt_id {
            arguments["attempt_id"] = json!(attempt_id);
        }
        if let Some(version) = request.version {
            arguments["version"] = json!(version);
        }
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
    let args: PublishArgs = parse_arguments(&function_arguments(payload)?)?;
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
    let store = coordinator.store().ok_or_else(|| {
        FunctionCallError::RespondToModel(format!("{PUBLISH_TOOL}: task store is unavailable"))
    })?;
    let result = store
        .publish_agent_partial_result(
            binding.root_session_id,
            binding.attempt_id,
            args.expected_version,
            args.result,
        )
        .await
        // Draft validation and version refusals occur before any write.
        .map_err(|error| assignment_refusal(PUBLISH_TOOL, "partial_result_validation", error))?;
    Ok(boxed_tool_output(output(
        binding.assignment_id,
        Some(result),
        None,
    )))
}

async fn get(invocation: ToolInvocation) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let args: GetArgs = parse_arguments(&function_arguments(invocation.payload.clone())?)?;
    let assignment_id = parse_assignment_id(GET_TOOL, &args.assignment_id)?;
    let coordinator = invocation.session.services.agent_control.task_coordinator();
    let task = load_authorized_task(
        coordinator, &invocation.step_context.turn, assignment_id, 0, GET_TOOL,
    ).await?;
    let attempt_id = args
        .attempt_id
        .as_deref()
        .map(AttemptId::parse)
        .transpose()
        .map_err(|error| task_store_error(GET_TOOL, error))?;
    if args.reconstruct_statuses && (attempt_id.is_none() || args.version != Some(2)) {
        return Err(status_recovery_error("supply an exact attempt_id and version 2"));
    }
    let store = coordinator.store().ok_or_else(|| {
        FunctionCallError::RespondToModel(format!("{GET_TOOL}: task store is unavailable"))
    })?;
    let root = task.assignment.root_session_id;
    let result = store
        .get_agent_partial_result(root.clone(), assignment_id, attempt_id, args.version)
        .await
        .map_err(|error| task_store_error(GET_TOOL, error))?;
    let mut response = output(assignment_id, result, Some(&args));
    if let Some(next) = &response.partial_result {
        if args.reconstruct_statuses || may_contain_status_publication(next) {
            let base = store
                .get_agent_partial_result(root.clone(), assignment_id, Some(next.attempt_id), Some(1))
                .await;
            let base = match base {
                Ok(base) => base,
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
        "Publish immutable, versioned PROVISIONAL evidence for your active bound attempt without ending the assignment. \
         Supply expected_version=0 initially, then the last worker publication version for this attempt, never a host checkpoint; \
         conflicting publications are rejected and an identical immediate retry is idempotent. \
         Copy actual intermediate evidence into result.evidence (not merely a worker-private artifact pointer), preserve source identities/hashes and limitations. \
         Source declarations are not host-verified acquisition or freshness proof. \
         The full result JSON is limited to 64 KiB. \
         Publication produces a task wake observation, not ancestor progress mail, accepted deliverables, a sealed receipt or terminal completion. \
         The parent retrieves it through agent_task/partial_result and independently evaluates it; \
         final receipt/completion workflows are unchanged.",
        object_schema([
            ("expected_version", JsonSchema::integer(Some("Latest worker version for this attempt, or 0 before the first worker publication even if host checkpoints exist.".into()))),
            ("result", object_schema([
                ("summary", JsonSchema::string(Some("Nonempty intermediate-result summary.".into()))),
                ("evidence", JsonSchema::string(Some("Nonempty self-contained evidence copied into shared task storage. Private references alone are insufficient.".into()))),
                ("sources", JsonSchema::array(object_schema([
                    ("identity", JsonSchema::string(Some("Exact source path/revision or immutable evidence identity.".into()))),
                    ("sha256", JsonSchema::string(Some("64 hexadecimal digits identifying the reported source bytes.".into()))),
                ], &["identity", "sha256"]), Some("1-128 worker-declared source identities; retain original hashes.".into()))),
                ("limitations", string_array_schema("Explicit limitations and unverified portions; use [] only when none are known.")),
                ("findings", JsonSchema::array(object_schema([
                    ("id", JsonSchema::string(Some("Original finding ID; unique within this report.".into()))),
                    ("defect", JsonSchema::string(None)),
                    ("trigger", JsonSchema::string(None)),
                    ("remedy", JsonSchema::string(None)),
                    ("locations", string_array_schema("All original locations; nonempty.")),
                    ("occurrence_count", JsonSchema::integer(Some("Positive original reported count; never infer unique-defect count.".into()))),
                    ("evidence", string_array_schema("All distinct original evidence, not only a representative; nonempty.")),
                ], &["id", "defect", "trigger", "remedy", "locations", "occurrence_count", "evidence"]), Some("Optional structured findings for lossless agent_task/group_findings. Uncertain overlap must retain separate occurrences.".into()))),
            ], &["summary", "evidence", "sources", "limitations"])),
        ], &["expected_version", "result"]),
    )
}

fn get_spec() -> ToolSpec {
    function_spec(
        GET_TOOL,
        "Retrieve durable PROVISIONAL evidence. \
         Supply attempt_id and version for an exact immutable publication. \
         Omit both for the current attempt. \
         Without version, get the latest worker publication (numbered from 1 per attempt) or, if none, the latest host checkpoint (1000001 or higher), not worker analysis. \
         Null means no matching publication, not successful completion. \
         Evidence, source identities and limitations are retained here, independently of worker-private artifacts; \
         oversized delivery uses the caller's ordinary read_tool_output recovery. \
         Partial results never establish acceptance or terminal completion. \
         Team read restrictions are identical to agent_task/get.",
        object_schema([
            ("assignment_id", assignment_id_schema()),
            ("attempt_id", JsonSchema::string(Some("Optional exact producer attempt; omitted selects the current attempt.".into()))),
            ("version", JsonSchema::integer(Some("Optional exact version (>=1); omitted prefers the latest worker publication over host checkpoints.".into()))),
            ("reconstruct_statuses", JsonSchema::boolean(Some("Recognized version-2 status reports automatically include reconstructed_statuses beside the unchanged report when the same attempt has a valid F00–F99 pass/fail/unknown version-1 baseline and the combined result fits delivery. Set true only to require reconstruction or an explicit refusal for an exact attempt_id and version 2. The original baseline remains available by exact version-1 lookup.".into()))),
        ], &["assignment_id"]),
    )
}
