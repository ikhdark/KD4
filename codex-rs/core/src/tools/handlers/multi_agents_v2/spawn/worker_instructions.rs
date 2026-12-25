//! Owns the instruction text a typed worker starts with.

use std::path::Path;

use codex_agent_task_store::AgentStatusClaim;
use codex_agent_task_store::Assignment;
use codex_agent_task_store::Attempt;
use codex_agent_task_store::CriterionStatus;
use codex_agent_task_store::RepoScope;
use codex_protocol::agent_execution_guidance as guidance;

use crate::tools::handlers::multi_agents_v2::schema::RECEIPT_TEMPLATE_STATUSES;

const RECEIPT_EVIDENCE_PLACEHOLDER: &str = "<actual result or locator>";
const RECEIPT_ARGUMENTS: &str = "Base agent_task/submit_receipt arguments for the contract admitted at spawn; \
    when submitting, use these directly, without printing its description first (replace each placeholder; \
    a correction may add criterion IDs but never removes the original IDs; \
    the host lists every file you patched, so add declared_changes ([{path, summary}]) only for a file whose change needs explaining; \
    add blockers, risks or next_action only when they exist; \
    omit validation_call_ids for auto-citation of unambiguous passing inspections on completed or needs_main receipts and current executions on completed receipts only; \
    for other passing native criteria or ambiguous evidence supply criterion_results[].evidence_ref with call_id):";

// Keep receipt instructions in child configuration, not the canonical capsule.
// Select access guidance and its matching receipt example together.
pub(in crate::tools::handlers::multi_agents_v2::spawn) fn append_worker_instructions(
    instructions: &mut String,
    assignment: &Assignment,
    attempt: &Attempt,
) {
    let mut sections = vec![guidance::TYPED_RECEIPT_LIFECYCLE];
    if assignment.write_scope.is_empty() {
        sections.extend([guidance::INVESTIGATOR, guidance::TYPED_READ_ONLY]);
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

    // Every typed worker submits a receipt. State the shape once with the
    // admitted criterion IDs to avoid a separate schema lookup.
    let criterion_status = CriterionStatus::ALL.iter().map(|status| status.as_str()).collect::<Vec<_>>().join("|");
    let results = assignment
        .effective_criteria(attempt.amendment.as_ref())
        .iter()
        .map(|criterion| {
            serde_json::json!({
                "criterion_id": criterion.id,
                "status": criterion_status,
                "evidence": RECEIPT_EVIDENCE_PLACEHOLDER,
            })
        })
        .collect::<Vec<_>>();
    let arguments = serde_json::json!({
        "status": RECEIPT_TEMPLATE_STATUSES.map(AgentStatusClaim::as_str).join("|"),
        "summary": "<outcome>",
        "criterion_results": results,
    });
    instructions.push_str(&format!("\n\n{RECEIPT_ARGUMENTS}\n{arguments}"));
}

fn is_json_file(scope: &RepoScope) -> bool {
    !scope.recursive
        && Path::new(&scope.path)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
}
