use codex_agent_task_store::AgentTaskBinding;
use codex_agent_task_store::AttemptId;
use codex_conversation::context::FINAL_ANSWER_HEADER;
use codex_context_fragments::ContextualUserFragment;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::InterAgentCommunication;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_output_truncation::approx_token_count;
use codex_utils_output_truncation::approx_tokens_from_byte_count;
use codex_utils_output_truncation::truncate_text;
use codex_verification::delegation::Settlement;
use sha2::Digest;
use sha2::Sha256;

use crate::agent::attempt_result::AgentAttemptResult;
use crate::agent::attempt_result::SOURCE_LISTS_OMITTED;
use crate::agent::attempt_result::stored_attempt_arguments;
use crate::agent::control::completion::{COMPLETE_ATTEMPT, PARTIAL_ATTEMPT};
use crate::agent::status::AgentHandoff;
use crate::context::InterAgentCompletionMessage;
use crate::tool_history::CHILD_REPORT_ORIGIN_PREFIX;

/// Holds a full inline attempt with its locators and a separate report. Each finished worker has
/// its own message, so this is not a bound on several that arrive together.
const COMPLETION_MESSAGE_MAX_TOKENS: usize = 7_000;
pub(crate) const NO_AUTHORED_REPORT: &str = "No authored report was delivered.";
/// Starts the receipt line of a completion message. Compaction recognizes both labels.
pub(crate) const TYPED_RECEIPT_LABEL: &str = "Receipt: agent_task(";
const PRODUCER_ATTEMPT_LABEL: &str = "Producer attempt: ";
pub(crate) const RESULT_RECOVERY_LABEL: &str = "\nFull result recovery: ";
const SEE_RECEIPT: &str = "See sealed receipt.";
const OPEN_PARENT_ROW: &str = concat!(
    "Before drafting, reconcile this open parent row. ",
    "If still current, use tools.update_plan({expected_revision, inventory:{dispositions:[{id,status,evidence}]}}). ",
    "read_attempt is the pinned Receipt above.",
);
const RECHECK_PARENT_ROW: &str =
    "First check read_assignment for live gates, prerequisites and sources; native settlement can still close this row.";
const INDEPENDENT_TERMINAL_EVENT: &str =
    "Independent terminal event: recover /observed_status before integration. It does not override the sealed disposition.";
const SUMMARY_ONLY_REPORT: &str =
    "Summary only: findings, errors, diagnostics or unresolved work may be omitted. Retrieve the complete result before accepting or integrating it.";
const HOST_DIAGNOSTICS_OMITTED: &str =
    "Material host diagnostics omitted (completion checks, verification gaps, advisories and/or delivery recovery); recover /host_diagnostics and /status from the Full result recovery artifact above.";
const CHILD_EVIDENCE_RETRIEVAL: &str =
    "For evidence IDs produced by this child, call read_tool_output with source_thread_id set to this report's source_thread_id; retain that argument on every continuation. Only an ancestor is authorized.";
const PROJECTED_STATUS_REPORT: &str =
    "Projected status below; original terminal event retained separately.";
const SURFACE_NOT_INLINE: &str =
    "Typed result not inline. Recover /status/completed_with_surface/surfaced_result from Full result recovery before integrating.";
const UNREAD_MESSAGE_FROM: &str = "Message that this agent had not read, from";
const COMPLETE_REPORT: &str = "Complete report below.";
const RECEIPT_NOT_INLINE: &str =
    " Receipt not inline. Use the pinned agent_task/get for criteria; /receipt in the report is only its text locator.";
const REPORT_IN_RECEIPT: &str = "Report in sealed receipt.";
const REPORT_IN_VERDICT: &str = "The worker's report only restates this verdict.";
const NEEDS_MAIN_HEADING: &str = "Agent handback — needs main action.";
const BLOCKED_HEADING: &str = "Agent handback — blocked.";
const ERROR_REPORT_OMITTED: &str =
    "Agent errored; authored error omitted. Retrieve the full result before deciding whether to retry. Respect attempt state and delegation policy.";
const REPORT_MISSING: &str =
    "No authored report. Retrieve the full result before accepting or integrating it.";
const REPORT_OMITTED: &str =
    "Authored report omitted. Retrieve the full result before accepting or integrating it.";

/// How much of an attempt's sealed result a completion message carries.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CarriedAttempt {
    Complete,
    Partial,
}

/// Reads only what the host wrote. A worker's report can quote any label.
pub(crate) fn carried_attempt(message: &str, attempt: AttemptId) -> Option<CarriedAttempt> {
    let producer = format!("{PRODUCER_ATTEMPT_LABEL}{attempt}");
    let mut lines = message.strip_prefix(FINAL_ANSWER_HEADER)?.lines()
        .take_while(|line| !InterAgentCompletionMessage::is_worker_output_notice(line));
    lines.find(|line| *line == producer)?;
    Some(if lines.any(|line| line == COMPLETE_ATTEMPT) {
        CarriedAttempt::Complete
    } else {
        CarriedAttempt::Partial
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReportCoverage {
    FullInline,
    SummaryOnly,
}

impl ReportCoverage {
    fn as_str(self) -> &'static str {
        match self {
            Self::FullInline => "full_inline",
            Self::SummaryOnly => "summary_only",
        }
    }
}

pub(crate) async fn inter_agent_completion_communication_with_diagnostics(
    (control, codex_home): (&crate::agent::AgentControl, &std::path::Path),
    (parent_thread_id, task_name): (ThreadId, AgentPath),
    (sender, sender_thread_id): (AgentPath, ThreadId),
    status: &AgentStatus,
    handoff: Option<AgentHandoff>,
    (binding, inline_attempt): (Option<&AgentTaskBinding>, Option<&AgentAttemptResult>),
    protected_host_summary: Option<&str>,
    pending_peer_mail: &[InterAgentCommunication],
) -> Result<Option<InterAgentCommunication>, String> {
    if !crate::agent::status::is_final(status) {
        return Ok(None);
    }
    let receipt = binding.map(|binding| {
        format!(
            "{TYPED_RECEIPT_LABEL}{})\n{PRODUCER_ATTEMPT_LABEL}{}",
            stored_attempt_arguments(binding.assignment_id, binding.attempt_id), binding.attempt_id,
        )
    });
    let receipt = receipt.as_deref();
    // Retain first, in the recipient's existing artifact namespace. A bounded
    // handoff must never be the only surviving copy of a report or surfaced result.
    let mut retained = serde_json::json!({
        "sender": sender, "source_thread_id": sender_thread_id,
        "status": status, "receipt": receipt, "host_diagnostics": protected_host_summary,
        "evidence_retrieval": CHILD_EVIDENCE_RETRIEVAL,
    });
    if !pending_peer_mail.is_empty() {
        retained["pending_peer_mail"] = serde_json::json!(pending_peer_mail);
    }
    if let Some(handoff) = handoff {
        retained["handoff_kind"] = serde_json::json!(handoff);
    }
    let displaced = inline_attempt.and_then(|snapshot| {
        snapshot.projected_from.as_ref().filter(|observed| {
            *observed != status && !matches!(observed, AgentStatus::Completed(None))
                && !snapshot.is_generated_report(observed)
                && !snapshot.receipt_quotes(observed)
        })
    });
    if let Some(observed) = displaced {
        retained["observed_status"] = serde_json::json!(observed);
    }
    let canonical = codex_tools::CanonicalToolResult::json(retained);
    let artifact = crate::tools::command_output_artifact::create_tool_history_output_artifact(
        codex_home, &parent_thread_id.to_string(), &canonical,
    ).await;
    let artifact_id = artifact.artifact_id().filter(|_| artifact.complete
        && artifact.retained_bytes == canonical.exact_bytes && artifact.unavailable_ranges.is_empty())
        .ok_or_else(|| format!("Full child result retention failed; no lossy completion was published: {}",
            artifact.error.as_deref().unwrap_or("incomplete artifact")))?;
    let mut recovery = crate::tools::command_output_artifact::pointer_recovery_recipe(&artifact_id, "");
    recovery["canonical_sha256"] = canonical.sha256.as_str().into();
    recovery["canonical_bytes"] = canonical.exact_bytes.into();
    // The retained report has a text locator at /receipt, not the sealed
    // object in agent_task/get. Distinguish them before any pointer read.
    if binding.is_some() {
        recovery["receipt_locator_only"] = "/receipt".into();
    }
    let recovery = format!("{}{RESULT_RECOVERY_LABEL}{recovery}", receipt.unwrap_or_default());
    let recovery = if displaced.is_some() {
        format!("{recovery}\n{INDEPENDENT_TERMINAL_EVENT}")
    } else { recovery };
    // A terminal tool may return a value independent of its display text, or
    // no display text at all. Never synthesize prose from that value. A pure
    // message carrier already delivers the entire answer in the payload.
    let surface_omitted = match status {
        AgentStatus::CompletedWithSurface {
            last_agent_message,
            surfaced_result,
        } => !last_agent_message.as_deref().is_some_and(|message| {
            surfaced_result.canonical_message.as_deref() == Some(message)
                && surfaced_result.value.as_object().is_some_and(|value| {
                    value.len() == 1
                        && value.get("message").and_then(serde_json::Value::as_str) == Some(message)
                })
        }),
        _ => false,
    };
    let report = if displaced.is_some() {
        PROJECTED_STATUS_REPORT
    } else if surface_omitted {
        SURFACE_NOT_INLINE
    } else {
        COMPLETE_REPORT
    };
    let receipt_note = if binding.is_some() {
        RECEIPT_NOT_INLINE
    } else {
        ""
    };
    let render = |receipt: &str, status: &AgentStatus| format_inter_agent_completion_message_with_diagnostics(
        task_name.clone(),
        sender.clone(),
        status,
        handoff,
        Some(receipt),
        protected_host_summary,
    ).ok_or_else(|| "terminal result has no completion envelope".to_string());
    // Never displace report text or protected diagnostics to fit a receipt.
    // The retained locator remains valid even when the inline snapshot fits.
    let inline = if let (Some(binding), Some(snapshot)) = (binding, inline_attempt)
        && let Some(attempt) = snapshot.inline(binding)
    {
        // Only the exact host rendering is recoverable from the inline receipt.
        // Independent prose, typed surfaces and protected diagnostics stay intact.
        let generated = !surface_omitted && (snapshot.projected_from.is_some() || snapshot.is_generated_report(status));
        let report = if generated { REPORT_IN_RECEIPT } else { report };
        let omitted = if snapshot.source_lists_omitted {
            format!("{SOURCE_LISTS_OMITTED}\n")
        } else {
            String::new()
        };
        let candidate = format!(
            "{recovery}\n{omitted}{COMPLETE_ATTEMPT}\n{attempt}\n{report}"
        );
        let (message, coverage) = if generated {
            let brief = match status {
                AgentStatus::Errored(_) => AgentStatus::Errored(SEE_RECEIPT.into()),
                AgentStatus::Stopped { stop_cause, .. } => AgentStatus::Stopped {
                    last_agent_message: Some(SEE_RECEIPT.into()), stop_cause: *stop_cause,
                },
                _ => AgentStatus::Completed(Some(String::new())),
            };
            render(&candidate, &brief)?
        } else {
            render(&candidate, status)?
        };
        (coverage == ReportCoverage::FullInline
            && approx_token_count(&message) < COMPLETION_MESSAGE_MAX_TOKENS)
            .then_some(message)
    } else {
        None
    };
    let inline = if inline.is_none()
        && let (Some(binding), Some(snapshot)) = (binding, inline_attempt)
        && let Some(verdict) = snapshot.bound_verdict(binding)
    {
        // A report rendered from this receipt repeats only what the verdict states.
        let (message, coverage) = if !surface_omitted && displaced.is_none() && snapshot.is_generated_report(status) {
            let candidate = format!("{recovery}\n{PARTIAL_ATTEMPT}\n{verdict}\n{REPORT_IN_VERDICT}");
            render(&candidate, &AgentStatus::Completed(Some(String::new())))?
        } else {
            render(&format!("{recovery}\n{PARTIAL_ATTEMPT}\n{verdict}\n{report}"), status)?
        };
        (coverage == ReportCoverage::FullInline
            && approx_token_count(&message) < COMPLETION_MESSAGE_MAX_TOKENS)
            .then_some(message)
    } else {
        inline
    };
    let (message, text_coverage) = match inline {
        Some(message) => (message, ReportCoverage::FullInline),
        None => render(&format!("{recovery}\n{report}{receipt_note}"), status)?,
    };
    let (mut message, coverage) = match text_coverage {
        ReportCoverage::FullInline if displaced.is_some() || surface_omitted => (message, ReportCoverage::SummaryOnly),
        ReportCoverage::FullInline => (message, ReportCoverage::FullInline),
        ReportCoverage::SummaryOnly => (
            render(&format!("{recovery}\n{SUMMARY_ONLY_REPORT}{receipt_note}"), status)?.0,
            ReportCoverage::SummaryOnly,
        ),
    };
    if approx_token_count(&message) >= COMPLETION_MESSAGE_MAX_TOKENS {
        return Err("Completion envelope exceeds its budget; full result retained but not delivered".into());
    }
    // Completion artifacts have no tool call to register their origin. Without
    // this, the existing recovery ledger silently ignores subsequent reads.
    control.register_child_report_artifact(
        parent_thread_id, artifact_id.to_string(),
        format!("{CHILD_REPORT_ORIGIN_PREFIX}{sender}:{sender_thread_id}:{}", coverage.as_str()),
        canonical.exact_bytes, canonical.sha256.clone(),
    ).await.map_err(|error| format!("Full child report tracking failed: {error}"))?;
    // Insert after recovery, so compaction cannot leave advice suggesting a
    // complete seal over a partial one. Never displace evidence or diagnostics.
    if let (Some(binding), Some(snapshot)) = (binding, inline_attempt)
        && let Some(settlement @ (Settlement::Ineligible | Settlement::Recheck)) = snapshot.bound_settlement(binding)
        && let Some(parent) = control.root_session_for_permissions(sender_thread_id).await
        && parent.thread_id() == parent_thread_id
        && let Some(row) = parent.spawn_handback(binding).await
        && let Some(start) = message.find(&recovery)
    {
        let mut route = format!("\n{OPEN_PARENT_ROW} {row}");
        if settlement == Settlement::Recheck {
            route.push(' ');
            route.push_str(RECHECK_PARENT_ROW);
        }
        if approx_tokens_from_byte_count(message.len() + route.len()) < COMPLETION_MESSAGE_MAX_TOKENS as u64 {
            message.insert_str(start + recovery.len(), &route);
        }
    }
    // Last, because other agents wrote it: nothing of it may pass for a fact of the host.
    for mail in pending_peer_mail.iter().filter(|mail| !mail.content.is_empty()) {
        let text = format!("\n\n{UNREAD_MESSAGE_FROM} {}:\n{}", mail.author, mail.content);
        if approx_tokens_from_byte_count(message.len() + text.len()) < COMPLETION_MESSAGE_MAX_TOKENS as u64 {
            message.push_str(&text);
        }
    }
    let mut communication =
        InterAgentCommunication::new(sender, task_name, message, false);
    if let AgentStatus::Errored(error) = status {
        let mut digest = Sha256::new();
        // Hash the full error, not its bounded display. Length framing avoids
        // ambiguous concatenations; the receipt distinguishes explicit retries.
        let receipt_identity = binding.map(|binding| binding.attempt_id.to_string());
        for part in [
            sender_thread_id.to_string().as_str(),
            communication.author.as_str(),
            communication.recipient.as_str(),
            receipt_identity.as_deref().unwrap_or_default(),
            error.as_str(),
        ] {
            digest.update((part.len() as u64).to_le_bytes());
            digest.update(part.as_bytes());
        }
        communication.id = Some(codex_protocol::ResponseItemId::from_server(format!(
            "agent-error-{}",
            hex::encode(digest.finalize()),
        )));
    }
    Ok(Some(communication))
}

fn format_inter_agent_completion_message_with_diagnostics(
    task_name: AgentPath,
    sender: AgentPath,
    status: &AgentStatus,
    handoff: Option<AgentHandoff>,
    receipt: Option<&str>,
    protected_host_summary: Option<&str>,
) -> Option<(String, ReportCoverage)> {
    let with_heading = |mut heading: String| {
        if let Some(summary) = protected_host_summary.filter(|summary| !summary.is_empty()) {
            heading.push_str("\n\n");
            heading.push_str(summary);
        }
        heading
    };
    let payload = match status {
        AgentStatus::Stopped {
            last_agent_message,
            stop_cause,
        } => {
            let cause = serde_json::to_string(stop_cause).unwrap_or_default();
            let protected = with_heading(format!("Host execution stop cause: {cause}."));
            return Some(format_bounded_inter_agent_completion_message(
                task_name,
                sender,
                last_agent_message.as_deref().unwrap_or(NO_AUTHORED_REPORT),
                false,
                receipt,
                Some(&protected),
            ));
        }
        AgentStatus::Completed(message)
        | AgentStatus::CompletedWithSurface {
            last_agent_message: message,
            ..
        } => message.as_deref().unwrap_or_default(),
        AgentStatus::Errored(error) => {
            if let Some(handoff) = handoff {
                let heading = match handoff {
                    AgentHandoff::NeedsMain => NEEDS_MAIN_HEADING,
                    AgentHandoff::Blocked => BLOCKED_HEADING,
                };
                let protected = with_heading(heading.to_string());
                return Some(format_bounded_inter_agent_completion_message(
                    task_name,
                    sender,
                    error,
                    false,
                    receipt,
                    Some(&protected),
                ));
            }
            return Some(format_bounded_inter_agent_completion_message(
                task_name,
                sender,
                &format!("Agent errored: {error}"),
                true,
                receipt,
                protected_host_summary,
            ));
        }
        AgentStatus::Shutdown => "Agent shut down.",
        AgentStatus::NotFound => "Agent was not found.",
        AgentStatus::PendingInit | AgentStatus::Running | AgentStatus::Interrupted => return None,
    };
    Some(format_bounded_inter_agent_completion_message(
        task_name,
        sender,
        payload,
        false,
        receipt,
        protected_host_summary,
    ))
}

/// Returns the rendered message and whether it carries the whole payload.
fn format_bounded_inter_agent_completion_message(
    task_name: AgentPath,
    sender: AgentPath,
    payload: &str,
    is_error: bool,
    receipt: Option<&str>,
    protected_host_summary: Option<&str>,
) -> (String, ReportCoverage) {
    // Only host-owned input gets protected space. Matching authored text in an
    // omitted middle section cannot suppress or replace these facts.
    let mut protected = protected_host_summary.unwrap_or_default().to_string();
    let render = |payload: &str, protected: &str| {
        let body = if protected.is_empty() {
            payload.to_string()
        } else {
            format!("{protected}\n\n{payload}")
        };
        InterAgentCompletionMessage::new(task_name.clone(), sender.clone(), body)
            .with_receipt(receipt)
            .render()
    };
    // The envelope only adds bytes. If its body already cannot fit, do not
    // allocate the complete authored report merely to reject that rendering.
    let body_bytes = payload.len().saturating_add(protected.len());
    if approx_tokens_from_byte_count(body_bytes) < COMPLETION_MESSAGE_MAX_TOKENS as u64 {
        let unabridged = render(payload, &protected);
        if approx_token_count(&unabridged) < COMPLETION_MESSAGE_MAX_TOKENS {
            return (unabridged, ReportCoverage::FullInline);
        }
    }

    let recovery_notice = if is_error {
        ERROR_REPORT_OMITTED
    } else if payload.is_empty() {
        REPORT_MISSING
    } else {
        REPORT_OMITTED
    };
    if approx_token_count(&render(recovery_notice, &protected)) >= COMPLETION_MESSAGE_MAX_TOKENS {
        // Preserve an explicit material-omission notice and exact recovery
        // identity rather than silently dropping the tail of host diagnostics.
        protected = format!(
            "{}\n{HOST_DIAGNOSTICS_OMITTED}",
            truncate_text(&protected, TruncationPolicy::Tokens(512))
        );
    }
    // Mandatory full recovery would deliver any authored excerpt twice. Keep
    // only host diagnostics, outcome and the exact existing recovery identity.
    (render(recovery_notice, &protected), ReportCoverage::SummaryOnly)
}
