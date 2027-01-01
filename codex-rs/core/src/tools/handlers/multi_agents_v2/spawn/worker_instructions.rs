//! Owns the instruction text a typed worker starts with.

use std::path::Path;

use codex_agent_task_store::AgentStatusClaim;
use codex_agent_task_store::Assignment;
use codex_agent_task_store::AssignmentRelation;
use codex_agent_task_store::CriterionStatus;
use codex_agent_task_store::RepoScope;
use codex_protocol::agent_execution_guidance as guidance;

use crate::tools::handlers::multi_agents_v2::schema::RECEIPT_TEMPLATE_STATUSES;

const RECEIPT_CRITERION_PLACEHOLDER: &str = "<id from requirements>";
const RECEIPT_EVIDENCE_PLACEHOLDER: &str = "<actual result or locator>";
const RECEIPT_ARGUMENTS: &str = concat!(
    "Base agent_task/submit_receipt arguments. ",
    "Replace the placeholders and submit directly without printing the description first. ",
    "criterion_results needs exactly one row for every id in the task capsule's requirements. ",
    "A correction may add criterion IDs, listed in its additional_requirements, but never removes the original IDs:",
);

// Keep receipt instructions in child configuration, not the canonical capsule.
// Select access guidance and its matching receipt example together.
// This text precedes the context that sibling workers share, so a value that
// differs per assignment ends their common cached prefix here. The capsule
// carries those values, including the criterion IDs.
pub(in crate::tools::handlers::multi_agents_v2::spawn) fn append_worker_instructions(
    instructions: &mut String,
    assignment: &Assignment,
    rival: bool,
) {
    let mut sections = vec![guidance::TYPED_RECEIPT_LIFECYCLE];
    let reviews = assignment.relation.is_some_and(|relation| relation.is_review());
    match assignment.relation {
        Some(AssignmentRelation::TakesOver(_)) => sections.push(guidance::SUCCESSOR),
        Some(AssignmentRelation::Reviews(_)) => sections.push(guidance::REVIEWER),
        None => {}
    }
    if rival {
        sections.push(guidance::RIVAL);
    }
    if assignment.write_scope.is_empty() {
        if !reviews {
            sections.push(guidance::INVESTIGATOR);
        }
        sections.push(guidance::TYPED_READ_ONLY);
    } else {
        sections.extend([guidance::IMPLEMENTER, guidance::TYPED_WRITABLE_VALIDATION]);
        if assignment.write_scope.iter().all(is_json_file) {
            sections.push(guidance::REPORT_FORMAT);
        }
    }
    if !assignment.dependencies.is_empty() {
        sections.push(guidance::TYPED_DEPENDENCY_RECEIPTS);
    }
    if !instructions.is_empty() {
        instructions.push_str("\n\n");
    }
    instructions.push_str(&sections.join("\n\n"));

    // Every typed worker submits a receipt. State the shape once to avoid a
    // separate schema lookup.
    let arguments = receipt_arguments([RECEIPT_CRITERION_PLACEHOLDER]);
    instructions.push_str(&format!("\n\n{RECEIPT_ARGUMENTS}\n{arguments}"));
}

/// The arguments of a report with one row for each of these criteria.
pub(in crate::tools::handlers::multi_agents_v2) fn receipt_arguments<'a>(
    criteria: impl IntoIterator<Item = &'a str>,
) -> serde_json::Value {
    let criterion_status = CriterionStatus::ALL.iter().map(|status| status.as_str()).collect::<Vec<_>>().join("|");
    let rows = criteria.into_iter().map(|id| serde_json::json!({
        "criterion_id": id,
        "status": criterion_status,
        "evidence": RECEIPT_EVIDENCE_PLACEHOLDER,
    })).collect::<Vec<_>>();
    serde_json::json!({
        "status": RECEIPT_TEMPLATE_STATUSES.map(AgentStatusClaim::as_str).join("|"),
        "summary": "<outcome>",
        "criterion_results": rows,
    })
}

fn is_json_file(scope: &RepoScope) -> bool {
    Path::new(&scope.path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
}
