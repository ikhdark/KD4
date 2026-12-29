//! Owns rendering a sealed agent receipt as text.

use codex_agent_task_store::AgentReceipt;
use codex_agent_task_store::CriterionStatus;
use codex_protocol::protocol::AgentStatus;

/// How many items of one receipt list the text shows.
pub(super) const DISPLAYED_ITEMS: usize = 8;

/// The parent-facing result of a sealed receipt. The receipt is the hand-off:
/// every audited worker spent one more request only restating it in prose.
pub(crate) fn receipt_handoff(receipt: &AgentReceipt) -> String {
    let mut text = format!(
        "Receipt sealed with status {}. {}",
        receipt.status.as_str(),
        receipt.summary.trim()
    );
    if let Some(reads) = &receipt.report_reads {
        text.push_str(&read_summary(reads));
    }
    let open = receipt
        .criterion_results
        .iter()
        .filter(|result| result.status != CriterionStatus::Passed)
        .map(|result| format!("{} {}", result.criterion_id, result.status.as_str()))
        .collect::<Vec<_>>();
    append_receipt_list(&mut text, "\nCriteria not passed: ", open.iter().map(String::as_str));
    append_receipt_list(
        &mut text,
        "\nChanged: ",
        receipt.declared_changes.iter().map(|change| change.path.as_str()),
    );
    append_receipt_list(&mut text, "\nBlockers: ", receipt.blockers.iter().map(String::as_str));
    append_receipt_list(&mut text, "\nRisks: ", receipt.risks.iter().map(String::as_str));
    append_receipt_next_action(&mut text, receipt.next_action.as_deref());
    text
}

const REPORT_ONLY: &str = "\nWorker report only; no source files matched for inspection.";

fn read_summary(reads: &codex_agent_task_store::ReportReads) -> String {
    if reads.files == 0 {
        return REPORT_ONLY.to_owned();
    }
    format!(
        "\nHost confirmed reads of {} files ({} complete). Conclusions are the worker's.",
        reads.files, reads.whole_files,
    )
}

pub(in crate::agent) fn append_receipt_list<'a>(
    text: &mut String,
    heading: &str,
    items: impl ExactSizeIterator<Item = &'a str>,
) {
    let count = items.len();
    if count == 0 {
        return;
    }
    text.push_str(heading);
    text.push_str(&items.take(DISPLAYED_ITEMS).collect::<Vec<_>>().join("; "));
    if count > DISPLAYED_ITEMS {
        text.push_str(&format!("; and {} more", count - DISPLAYED_ITEMS));
    }
}

pub(in crate::agent) fn append_receipt_next_action(text: &mut String, next: Option<&str>) {
    if let Some(next) = next.map(str::trim).filter(|next| !next.is_empty()) {
        text.push_str("\nNext action: ");
        text.push_str(next);
    }
}

pub(super) fn receipt_error_status(
    receipt: &codex_agent_task_store::AgentReceipt,
    summary: &str,
) -> AgentStatus {
    let status = receipt.status.as_str();
    let mut message = format!("durable typed receipt status: {status}: {summary}");
    append_receipt_list(&mut message, "\nBlockers: ", receipt.blockers.iter().map(String::as_str));
    append_receipt_next_action(&mut message, receipt.next_action.as_deref());
    AgentStatus::Errored(message)
}
