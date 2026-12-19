//! Nonterminal evidence uses the task store, not ancestor progress mail or a
//! worker-private artifact. Reads retain the existing team boundary.

use std::collections::BTreeMap;

use super::*;
use codex_agent_task_store::AgentPartialResult;
use codex_agent_task_store::PartialResultDraft;

const PUBLISH_TOOL: &str = "publish_agent_partial_result";
const GET_TOOL: &str = "get_agent_partial_result";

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
define_handler!(GroupAgentFindingsHandler, "group_agent_findings", group_spec, group, true);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FindingReportRef {
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
    version: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupArgs {
    results: Vec<FindingReportRef>,
}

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

async fn group(invocation: ToolInvocation) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let ToolPayload::Function { ref arguments } = invocation.payload else {
        return Err(FunctionCallError::RespondToModel("group_agent_findings requires function arguments".into()));
    };
    let args: GroupArgs = parse_arguments(arguments)?;
    if args.results.is_empty() {
        return Err(FunctionCallError::RespondToModel("finding report selection cannot be empty".into()));
    }
    let coordinator = invocation.session.services.agent_control.task_coordinator();
    let store = coordinator.store().ok_or_else(||
        FunctionCallError::RespondToModel("finding report store unavailable".into()))?;
    let mut seen = BTreeSet::new();
    let mut reports = Vec::new();
    for reference in args.results {
        if !seen.insert((reference.assignment_id, reference.attempt_id, reference.version)) {
            return Err(FunctionCallError::RespondToModel("duplicate report reference; no occurrence counts were combined".into()));
        }
        let task = load_authorized_task(coordinator, &invocation.step_context.turn,
            reference.assignment_id, 0, "group_agent_findings").await?;
        let result = store.get_agent_partial_result(task.assignment.root_session_id,
            reference.assignment_id, Some(reference.attempt_id), Some(reference.version)).await
            .map_err(|error| task_store_error("group_agent_findings", error))?
            .ok_or_else(|| FunctionCallError::RespondToModel("selected immutable finding report is unavailable; selection was not silently omitted".into()))?;
        reports.push(result);
    }
    // Equality is deliberately conservative. Similar prose, common paths, or a
    // common defect alone are never a causal-equivalence proof. Different source
    // hashes, locations, report evidence or limitations keep separate groups and
    // verification obligations, even when the finding's own fields match.
    // Serialize shared report context once, not once per finding. Keys borrow
    // these immutable contexts and findings; original reports remain untouched.
    let report_contexts = reports.iter().map(|report| {
        serde_json::to_string(&(
            &report.repository_id, &report.workspace_id, &report.result.sources,
            &report.result.evidence, &report.result.limitations,
        ))
    }).collect::<Result<Vec<_>, _>>()
        .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
    let mut exact = std::collections::BTreeMap::new();
    let mut candidates = std::collections::BTreeMap::<String, Vec<usize>>::new();
    let mut groups = Vec::<JsonValue>::new();
    for (report_index, report) in reports.iter().enumerate() {
        for (finding_index, finding) in report.result.findings.iter().enumerate() {
            let key = (
                &report_contexts[report_index],
                &finding.defect, &finding.trigger, &finding.remedy,
                &finding.locations, &finding.evidence,
            );
            let index = if let Some(index) = exact.get(&key) { *index } else {
                let index = groups.len();
                exact.insert(key, index);
                groups.push(json!({"kind":"exact_report_equivalence", "members":[], "reported_occurrence_count":0_u64}));
                let candidate = serde_json::to_string(&(&finding.defect, &finding.trigger, &finding.remedy))
                    .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
                candidates.entry(candidate).or_default().push(index);
                index
            };
            let count = groups[index]["reported_occurrence_count"].as_u64().unwrap_or(0)
                .checked_add(finding.occurrence_count).ok_or_else(||
                    FunctionCallError::RespondToModel("reported occurrence count overflow; original reports remain retained".into()))?;
            groups[index]["reported_occurrence_count"] = json!(count);
            groups[index]["members"].as_array_mut().ok_or_else(||
                FunctionCallError::RespondToModel("invalid finding group".into()))?
                .push(json!({"report_index":report_index, "finding_index":finding_index, "original_id":finding.id}));
        }
    }
    let verification_candidates = candidates.into_values().filter(|indices| indices.len() > 1)
        .map(|indices| json!({"groups":indices, "reason":"matching defect/trigger/remedy but distinct locations, repository/workspace, source identities, evidence or limitations; verify every occurrence separately"}))
        .collect::<Vec<_>>();
    let output = codex_tools::JsonToolOutput::new(json!({
        "reports":reports, "groups":groups, "verification_candidates":verification_candidates,
        "acceptance":"not_evaluated", "discards_reports":false,
        "count_semantics":"sum of original reported counts, not unique physical defects",
    }));
    crate::tools::context::ensure_exact_model_delivery(&output, &invocation)?;
    // A large nested group can be returned as a recovery pointer instead
    // of the reports. Leave those wakes deliverable rather than acknowledging
    // an acquisition that did not include the report bodies.
    let reports_inline = !matches!(
        invocation.source,
        crate::tools::context::ToolCallSource::CodeMode { .. }
    ) || serde_json::to_vec(output.value()).is_ok_and(|encoded| {
        encoded.len() <= codex_code_mode::host::MAX_FRAME_BYTES / 2 - 1024 * 1024
    });
    if reports_inline && reports_fit(&output, &invocation).await && let Some(root) = coordinator.root_session_id() {
        record_result_consumption(&invocation, &store, &root, &reports).await;
    }
    Ok(boxed_tool_output(output))
}

fn group_spec() -> ToolSpec {
    function_spec("group_agent_findings",
        "Losslessly group findings from exact immutable worker partial-result versions. Only identical defect, trigger, remedy, locations, repository/workspace, source identities/hashes, finding and report evidence, and report limitations form a group; each original report, finding ID, location, evidence and occurrence count remains in reports, indexed by group members. Counts sum reported occurrences, not unique physical defects. Matching defect/trigger/remedy with distinct evidence, locations or limitations remains a verification candidate, not permission to discard a report or skip any occurrence. Provisional claims are not independently verified by grouping. Missing, unauthorized or duplicate report selections fail the whole call instead of silently narrowing coverage. Reports without structured findings remain intact. This read-only tool does not change acceptance, receipts, gates or work obligations.",
        object_schema([("results", JsonSchema::array(object_schema([
            ("assignment_id", assignment_id_schema()),
            ("attempt_id", JsonSchema::string(None)),
            ("version", JsonSchema::integer(Some("Exact immutable partial-result version, starting at 1.".into()))),
        ], &["assignment_id", "attempt_id", "version"]), Some("Nonempty exact immutable worker report selections; none may be omitted on failure.".into())))], &["results"]),
    )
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

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum FindingStatus {
    Pass,
    Fail,
    Unknown,
}

type StatusMap = BTreeMap<String, FindingStatus>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusDelta {
    base: u32,
    set: StatusMap,
    remove: Vec<String>,
}

#[derive(Serialize)]
struct ReconstructedStatuses {
    base_version: u32,
    version: u32,
    statuses: StatusMap,
}

fn valid_status_id(id: &str) -> bool {
    matches!(id.as_bytes(), [b'F', b'0'..=b'9', b'0'..=b'9'])
}

fn valid_status_ids(statuses: &StatusMap) -> bool {
    statuses.keys().all(|id| valid_status_id(id))
}

fn may_contain_status_publication(result: &AgentPartialResult) -> bool {
    result.version == 2
        && serde_json::from_str::<JsonValue>(&result.result.evidence)
            .ok()
            .and_then(|wire| {
                wire.as_object().map(|fields| {
                    (fields.contains_key("base")
                        && fields.contains_key("set")
                        && fields.contains_key("remove"))
                        || fields.keys().all(|id| valid_status_id(id))
                })
            })
            .unwrap_or(false)
}

fn reconstruct_statuses(
    base: &AgentPartialResult,
    next: &AgentPartialResult,
) -> Result<ReconstructedStatuses, &'static str> {
    if base.assignment_id != next.assignment_id
        || base.attempt_id != next.attempt_id
        || base.version != 1
        || next.version != 2
    {
        return Err("expected exact versions 1 and 2 of the same attempt");
    }
    let mut statuses: StatusMap =
        serde_json::from_str(&base.result.evidence).map_err(|_| "invalid base snapshot")?;
    if !valid_status_ids(&statuses) {
        return Err("invalid base snapshot");
    }
    let wire: JsonValue =
        serde_json::from_str(&next.result.evidence).map_err(|_| "invalid status publication")?;
    if wire.get("base").is_some() {
        let delta: StatusDelta =
            serde_json::from_value(wire).map_err(|_| "invalid status delta")?;
        let removals: BTreeSet<_> = delta.remove.iter().collect();
        if delta.base != base.version
            || !valid_status_ids(&delta.set)
            || removals.len() != delta.remove.len()
            || removals
                .iter()
                .any(|id| !statuses.contains_key(*id) || delta.set.contains_key(*id))
        {
            return Err("invalid status delta");
        }
        for id in &delta.remove {
            statuses.remove(id);
        }
        statuses.extend(delta.set);
    } else {
        statuses = serde_json::from_value(wire).map_err(|_| "invalid full snapshot")?;
        if !valid_status_ids(&statuses) {
            return Err("invalid full snapshot");
        }
    }
    Ok(ReconstructedStatuses {
        base_version: base.version,
        version: next.version,
        statuses,
    })
}

#[derive(Serialize)]
struct PartialResultOutput {
    partial_result: Option<AgentPartialResult>,
    acceptance: &'static str,
    completes_assignment: bool,
    retrieval: JsonValue,
    #[serde(skip_serializing_if = "Option::is_none")]
    reconstructed_statuses: Option<ReconstructedStatuses>,
}

// Use the existing complete JSON retention/projection path for both direct
// and Code Mode calls. Parents acquire their own recoverable artifact on read.
impl ToolOutput for PartialResultOutput {
    fn log_preview(&self) -> String {
        tool_output_json_text(self, GET_TOOL)
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        crate::tools::handlers::multi_agents_common::tool_output_projection_metadata(self, true)
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<codex_tools::CanonicalToolResult> {
        serde_json::to_value(self)
            .ok()
            .map(codex_tools::CanonicalToolResult::json)
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        tool_output_response_item(call_id, payload, self, Some(true), GET_TOOL)
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        tool_output_code_mode_result(self, GET_TOOL)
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
        acceptance: "not_evaluated",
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
        .map_err(|error| match error {
            // Draft validation and version refusals occur before any write.
            StoreError::InvalidAssignment(_) => FunctionCallError::structured(
                codex_protocol::tool_failure::ToolFailure::handler_refusal(
                    codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
                    format!("{PUBLISH_TOOL}: {error}"),
                    "partial_result_validation",
                ),
            ),
            _ => task_store_error(PUBLISH_TOOL, error),
        })?;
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

fn status_recovery_error(message: &str) -> FunctionCallError {
    FunctionCallError::RespondToModel(format!("{GET_TOOL}: provisional status recovery: {message}"))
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
        "Publish immutable, versioned PROVISIONAL evidence for your active bound attempt without ending the assignment. Supply expected_version=0 initially, then the last worker publication version for this attempt, never a host checkpoint; conflicting publications are rejected and an identical immediate retry is idempotent. Copy actual intermediate evidence into result.evidence (not merely a worker-private artifact pointer), preserve source identities/hashes and limitations. Source declarations are not host-verified acquisition or freshness proof. The full result JSON is limited to 64 KiB. Publication produces a task wake observation, not ancestor progress mail, accepted deliverables, a sealed receipt or terminal completion. The parent retrieves it through agent_task/partial_result and independently evaluates it; final receipt/completion workflows are unchanged.",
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
        "Retrieve durable PROVISIONAL evidence. Supply attempt_id and version for an exact immutable publication. Omit both for the current attempt. Without version, get the latest worker publication (numbered from 1 per attempt) or, if none, the latest host checkpoint (1000001 or higher), not worker analysis. Null means no matching publication, not successful completion. Evidence, source identities and limitations are retained here, independently of worker-private artifacts; oversized delivery uses the caller's ordinary read_tool_output recovery. Partial results never establish acceptance or terminal completion. Team read restrictions are identical to agent_task/get.",
        object_schema([
            ("assignment_id", assignment_id_schema()),
            ("attempt_id", JsonSchema::string(Some("Optional exact producer attempt; omitted selects the current attempt.".into()))),
            ("version", JsonSchema::integer(Some("Optional exact version (>=1); omitted prefers the latest worker publication over host checkpoints.".into()))),
            ("reconstruct_statuses", JsonSchema::boolean(Some("Recognized version-2 status reports automatically include reconstructed_statuses beside the unchanged report when the same attempt has a valid F00–F99 pass/fail/unknown version-1 baseline and the combined result fits delivery. Set true only to require reconstruction or an explicit refusal for an exact attempt_id and version 2. The original baseline remains available by exact version-1 lookup.".into()))),
        ], &["assignment_id"]),
    )
}
