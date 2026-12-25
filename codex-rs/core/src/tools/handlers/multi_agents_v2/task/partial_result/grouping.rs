//! Owns grouping identical findings across worker reports.

use crate::agent::control::completion::Acceptance;
use super::GROUP_TOOL;
use super::record_result_consumption;
use super::reports_fit;
use super::super::*;

const DUPLICATE_REPORT: &str = "duplicate report reference; no occurrence counts were combined";
const REPORT_UNAVAILABLE: &str =
    "selected immutable finding report is unavailable; selection was not silently omitted";
const OCCURRENCE_OVERFLOW: &str =
    "reported occurrence count overflow; original reports remain retained";
const VERIFICATION_CANDIDATE_REASON: &str =
    "matching defect/trigger/remedy but distinct locations, repository/workspace, source identities, evidence or limitations; verify every occurrence separately";
const OCCURRENCE_COUNT_SEMANTICS: &str =
    "sum of original reported counts, not unique physical defects";
const GROUPED_REPORT_VERSION: &str = "Exact immutable partial-result version, starting at 1.";
const GROUPED_REPORTS: &str =
    "Nonempty exact immutable worker report selections; none may be omitted on failure.";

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

pub(super) async fn group(invocation: ToolInvocation) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let ToolPayload::Function { ref arguments } = invocation.payload else {
        return Err(FunctionCallError::RespondToModel(format!(
            "{GROUP_TOOL} requires function arguments"
        )));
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
            return Err(FunctionCallError::RespondToModel(DUPLICATE_REPORT.into()));
        }
        let task = load_authorized_task(coordinator, &invocation.step_context.turn,
            reference.assignment_id, 0, GROUP_TOOL).await?;
        let result = store.get_agent_partial_result(task.assignment.root_session_id,
            reference.assignment_id, Some(reference.attempt_id), Some(reference.version)).await
            .map_err(|error| task_store_error(GROUP_TOOL, error))?
            .ok_or_else(|| FunctionCallError::RespondToModel(REPORT_UNAVAILABLE.into()))?;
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
                    FunctionCallError::RespondToModel(OCCURRENCE_OVERFLOW.into()))?;
            groups[index]["reported_occurrence_count"] = json!(count);
            groups[index]["members"].as_array_mut().ok_or_else(||
                FunctionCallError::RespondToModel("invalid finding group".into()))?
                .push(json!({"report_index":report_index, "finding_index":finding_index, "original_id":finding.id}));
        }
    }
    let verification_candidates = candidates.into_values().filter(|indices| indices.len() > 1)
        .map(|indices| json!({"groups":indices, "reason":VERIFICATION_CANDIDATE_REASON}))
        .collect::<Vec<_>>();
    let output = codex_tools::JsonToolOutput::new(json!({
        "reports":reports, "groups":groups, "verification_candidates":verification_candidates,
        "acceptance":Acceptance::NotEvaluated, "discards_reports":false,
        "count_semantics":OCCURRENCE_COUNT_SEMANTICS,
    }));
    // Retention is not acquisition. Leave wakes pending for reports that do not fit.
    if !reports_fit(&output, &invocation).await {
        return crate::tools::context::deliver_exact_or_retain(output, &invocation).await;
    }
    // A large nested group can be returned as a recovery pointer instead
    // of the reports. Leave those wakes deliverable rather than acknowledging
    // an acquisition that did not include the report bodies.
    let reports_inline = !matches!(
        invocation.source,
        crate::tools::context::ToolCallSource::CodeMode { .. }
    ) || serde_json::to_vec(output.value()).is_ok_and(|encoded| {
        encoded.len() <= codex_code_mode::host::MAX_FRAME_BYTES / 2 - 1024 * 1024
    });
    if reports_inline && let Some(root) = coordinator.root_session_id() {
        record_result_consumption(&invocation, &store, &root, &reports).await;
    }
    Ok(boxed_tool_output(output))
}

const GROUP_FINDINGS: &str = concat!(
    "Group identical findings from exact worker partial-result versions. ",
    "Every original report stays intact in reports, indexed by the group members. ",
    "Findings that share defect, trigger and remedy but differ in evidence, locations or limitations are only candidates to verify, never a reason to drop a report or occurrence. ",
    "Counts sum reported occurrences, not unique defects. ",
    "A missing, unauthorized or duplicate selection fails the whole call. ",
    "Grouping verifies nothing and changes no gate, receipt or obligation.",
);

pub(super) fn group_spec() -> ToolSpec {
    function_spec(GROUP_TOOL,
        GROUP_FINDINGS,
        object_schema([("results", JsonSchema::array(object_schema([
            ("assignment_id", assignment_id_schema()),
            ("attempt_id", JsonSchema::string(None)),
            ("version", JsonSchema::integer(Some(GROUPED_REPORT_VERSION.into()))),
        ], &["assignment_id", "attempt_id", "version"]), Some(GROUPED_REPORTS.into())))], &["results"]),
    )
}
