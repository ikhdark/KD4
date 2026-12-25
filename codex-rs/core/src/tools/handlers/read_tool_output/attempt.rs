//! Owns the record of one recovery attempt from start to settlement.

use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;

pub(super) enum RecoveryPhase {
    Arguments,
    Authorization,
    MetadataAudit,
    Selectors,
    CommandSelection,
    CommandDelivery,
    SnapshotLoad,
    Selection,
    Delivery,
}

pub(super) enum RecoverySettlement {
    Abandoned,
    Returned,
    Failed,
}

#[derive(Clone, Copy, Default)]
pub(super) struct ObservedSelection {
    pub(super) successful: bool,
    pub(super) complete: bool,
    pub(super) retained_artifact_complete: bool,
}

pub(super) struct RecoveryAttemptObservation<'a> {
    pub(super) timing: &'a codex_turn_timing::turn_timing::TurnTimingState,
    pub(super) thread_id: &'a codex_protocol::ThreadId,
    pub(super) turn_id: &'a str,
    pub(super) call_id: &'a str,
    pub(super) source_thread_id: codex_protocol::ThreadId,
    pub(super) artifact_id: String,
    pub(super) started: std::time::Instant,
    pub(super) phase: RecoveryPhase,
    pub(super) settlement: RecoverySettlement,
    pub(super) audit_only: bool,
    pub(super) source: &'a ToolCallSource,
    pub(super) selection: Option<ObservedSelection>,
    pub(super) requested_selectors: serde_json::Value,
    pub(super) prior_evidence: serde_json::Value,
    pub(super) selected_identity: serde_json::Value,
    pub(super) native_response_bytes: Option<u64>,
}

impl Drop for RecoveryAttemptObservation<'_> {
    fn drop(&mut self) {
        let ended = std::time::Instant::now();
        let phase = match self.phase {
            RecoveryPhase::Arguments => "arguments",
            RecoveryPhase::Authorization => "authorization",
            RecoveryPhase::MetadataAudit => "metadata_audit",
            RecoveryPhase::Selectors => "selectors",
            RecoveryPhase::CommandSelection => "command_selection",
            RecoveryPhase::CommandDelivery => "command_delivery",
            RecoveryPhase::SnapshotLoad => "snapshot_load",
            RecoveryPhase::Selection => "selection",
            RecoveryPhase::Delivery => "delivery",
        };
        // Completion describes returning an output, not selection success.
        let (settlement, completed) = match self.settlement {
            RecoverySettlement::Abandoned => ("abandoned", false),
            RecoverySettlement::Returned => ("returned", true),
            RecoverySettlement::Failed => ("failed", false),
        };
        let delivery_scope = match self.source {
            ToolCallSource::Direct => "direct",
            ToolCallSource::CodeMode { .. } => "code_mode",
        };
        let selection = self.selection.unwrap_or_default();
        if !self.audit_only {
            self.timing.record_artifact_recovery(self.call_id, self.started, ended, serde_json::json!({
                "artifact_id":self.artifact_id, "source_thread_id":self.source_thread_id,
                "phase":phase, "completed":completed, "settlement":settlement,
                "selection_observed":self.selection.is_some(),
                "selection_successful":selection.successful,
                "selection_complete":selection.complete,
                "retained_artifact_complete":selection.retained_artifact_complete,
                "delivery_scope":delivery_scope, "model_delivery_verified":false,
                "requested_selectors":self.requested_selectors,
                "prior_evidence":self.prior_evidence,
                "selected_identity":self.selected_identity,
                "native_response_bytes":self.native_response_bytes,
                "response_scope":"final native selection JSON including inspection metadata, before model projection; not model-visible tokens",
            }));
        }
        tracing::info!(target: super::LOG_TARGET, { event.name = "codex.tool_output_recovery.attempt_finished",
            thread_id = %self.thread_id, turn_id = self.turn_id, call_id = self.call_id,
            source_thread_id = %self.source_thread_id, artifact_id = self.artifact_id.as_str(),
            phase = phase, completed = completed, settlement = settlement,
            delivery_scope = delivery_scope,
            selection_observed = self.selection.is_some(),
            selection_successful = selection.successful,
            selection_complete = selection.complete,
            retained_artifact_complete = selection.retained_artifact_complete,
            model_delivery_verified = false,
            requested_selectors_json = %self.requested_selectors,
            prior_evidence_json = %self.prior_evidence,
            native_response_bytes = self.native_response_bytes,
            elapsed_us = u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX),
            elapsed_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX) },
            "output recovery attempt settled (including failed and abandoned attempts)");
        if let Some(metrics) = codex_otel::global() {
            let _ = metrics.counter("codex.tool_output_recovery.attempt", 1,
                &[("phase", phase), ("completed", if completed { "true" } else { "false" })]);
        }
    }
}

pub(super) fn record_recovery_metrics(invocation: &ToolInvocation) {
    let in_cell = matches!(&invocation.source, ToolCallSource::CodeMode { .. });
    invocation
        .step_context
        .turn
        .turn_timing_state
        .record_tool_output_recovery(in_cell, /*retruncation_count*/ 0);
    if let ToolCallSource::CodeMode { cell_id, .. } = &invocation.source {
        invocation
            .session
            .services
            .code_mode_service
            .record_packet_tool_output_recovery(cell_id);
    }
}
