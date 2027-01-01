//! Owns replacing oversized agent reports by a recoverable snapshot.

use std::sync::Arc;

use codex_tools::builtin_specs::CompletedAgentStatus;
use serde_json::json;

use crate::agent::control::AgentReportIdentity;
use crate::agent::control::AgentReportSnapshot;
use super::ListAgentsResult;
use super::ListedAgentStatus;
use super::super::*;

// Bound repeated report bodies while keeping membership and structural status inline.

const FULL_ERROR_LOCATION: &str = "Full error in completed_report_recovery";
const FULL_MESSAGE_LOCATION: &str = "Full message in completed_report_recovery";

/// The list shows failure texts up to this length. Longer ones are
/// shortened to the excerpt, which names the claim and its first finding.
const INLINE_FAILURE_CHARS: usize = 200;
const FAILURE_EXCERPT_CHARS: usize = 150;

fn excerpt(text: &str, location: &str) -> Option<String> {
    text.chars().nth(INLINE_FAILURE_CHARS)?;
    let start = text.chars().take(FAILURE_EXCERPT_CHARS).collect::<String>();
    Some(format!("{start}... {location}"))
}

/// The shortened form of a long failure, which keeps its classification.
fn shortened_failure(status: &AgentStatus) -> Option<AgentStatus> {
    match status {
        AgentStatus::Errored(error) => excerpt(error, FULL_ERROR_LOCATION).map(AgentStatus::Errored),
        AgentStatus::Stopped { last_agent_message: Some(message), stop_cause } => Some(AgentStatus::Stopped {
            last_agent_message: Some(excerpt(message, FULL_MESSAGE_LOCATION)?),
            stop_cause: *stop_cause,
        }),
        _ => None,
    }
}

impl ListAgentsResult {
    /// The reports that `omit_reports` takes out of the list.
    pub(super) fn report_sources(&self) -> Vec<ReportSource<'_>> {
        self.agents.iter().filter_map(|agent| {
            let status = &agent.agent_status;
            let long_failure = status.full().is_some_and(|status| shortened_failure(status).is_some());
            if status.has_completed_report() || long_failure {
                return Some(ReportSource {
                    name: agent.agent_name.as_str(),
                    status: status.full()?,
                    cold_revision: agent.cold_report_revision.as_ref(),
                });
            }
            None
        }).collect()
    }

    pub(super) fn omit_reports(&mut self) {
        for agent in &mut self.agents {
            // Keep the exact failure/stop classification; only the report text
            // moves to immutable recovery. Never invent a surfaced value.
            agent.agent_status = match agent.agent_status.full().map(Arc::as_ref) {
                Some(AgentStatus::Completed(_)) => ListedAgentStatus::StatusOnly(CompletedAgentStatus::Completed),
                Some(AgentStatus::CompletedWithSurface { .. }) => ListedAgentStatus::StatusOnly(CompletedAgentStatus::CompletedWithSurface),
                Some(status) => match shortened_failure(status) {
                    Some(short) => ListedAgentStatus::Full(Arc::new(short)),
                    None => continue,
                },
                None => continue,
            };
        }
    }
}

pub(super) struct ReportSource<'a> {
    name: &'a str,
    status: &'a Arc<AgentStatus>,
    cold_revision: Option<&'a crate::agent::status::ColdAgentReportRevision>,
}

pub(super) async fn retain_agent_reports(
    session: &Arc<crate::session::Session>,
    call_id: String,
    reports: &[ReportSource<'_>],
) -> Result<JsonValue, String> {
    let cached = session.agent_report_snapshot.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    if let Some(cached) = cached
        && cached.reports.len() == reports.len()
        && cached.reports.iter().zip(reports).all(|((path, previous), report)| {
            path == report.name && previous.matches(report.status, report.cold_revision)
        })
        && let Some(artifact_id) = session.reusable_protected_tool_artifact(
            &cached.call_id, cached.bytes, &cached.sha256,
        ).await
    {
        return Ok(ReportSnapshot::Agents.recovery(&artifact_id, cached.bytes, &cached.sha256));
    }

    // The visible polling revision does not include hidden report contents.
    // Retention is keyed to the owner status or durable receipt identity.
    let snapshot = json!({"agents": reports.iter().map(|report| json!({
        "agent_name": report.name,
        "agent_status": report.status.as_ref(),
    })).collect::<Vec<_>>()});
    let canonical = Arc::new(codex_tools::CanonicalToolResult::json(snapshot));
    let artifact_id = retain_snapshot(session, call_id.clone(), &canonical).await?;
    *session.agent_report_snapshot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some(Arc::new(AgentReportSnapshot {
            reports: reports.iter().map(|report| {
                let identity = match report.cold_revision {
                    Some(revision) => AgentReportIdentity::Cold(revision.clone()),
                    None => AgentReportIdentity::Loaded(Arc::downgrade(report.status)),
                };
                (report.name.to_string(), identity)
            }).collect(),
            call_id,
            bytes: canonical.exact_bytes,
            sha256: canonical.sha256.clone(),
        }));
    Ok(ReportSnapshot::Agents.recovery(&artifact_id, canonical.exact_bytes, &canonical.sha256))
}
