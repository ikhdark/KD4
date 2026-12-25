//! Assembles the measurement evidence packet of a snapshot.

use std::collections::BTreeMap;

use codex_protocol::protocol::TurnTimingCounters;
use codex_protocol::protocol::TurnTimingModelRequest;

use super::super::TurnTimingSnapshot;

impl TurnTimingSnapshot {
    pub(super) fn measurement_packet(
        &self,
        profile: &super::super::TurnTimingProfile,
        model_requests: &Vec<TurnTimingModelRequest>,
        counters: &TurnTimingCounters,
    ) -> (Option<serde_json::Value>, Option<serde_json::Value>) {
        let scope = format!("native-turn:{}", model_requests.first()
            .and_then(|request: &TurnTimingModelRequest| request.sampling_request_id.as_deref())
            .map(str::to_owned).unwrap_or_else(|| self.started_at_unix_ms.unwrap_or_default().to_string()));
        let (mut measurement_evidence, recovery_telemetry) = profile.measurements.snapshot(
            model_requests, profile.inclusive_duration_ns,
            self.activity_timeline.clock_domain_id.as_deref(), &scope,
            &profile.retry_measurements,
        );
        if let Some(evidence) = measurement_evidence.as_mut() {
            // These counters advance at guard_notice_delivered, not for
            // every steering message recorded on the wire.
            use super::super::ConvergenceGuardNotice;
            evidence["steeringNotices"]["armedByKind"] = serde_json::json!(BTreeMap::from([
                (ConvergenceGuardNotice::ProgressAssessment, counters.progress_assessment_count),
                (ConvergenceGuardNotice::BatchingAdvice, counters.batching_advice_count),
                (ConvergenceGuardNotice::WaitAdvice, counters.wait_advice_count),
            ]));
            evidence["operations"] = profile.measurements.operations.snapshot(
                &profile.tool_calls, &evidence["nestedDependencies"]);
            evidence["structural"] = profile.measurements.structural_snapshot();
        }
        if !self.activity_timeline.tail_unknown {
            let evidence = measurement_evidence.get_or_insert_with(|| serde_json::json!({"schemaVersion": 1}));
            evidence["modelExecutionBasis"] = serde_json::json!("physical_attempts_v1");
            let rows = profile.model_requests.iter().filter_map(|request| {
                let id = request.sampling_request_id.as_deref()?;
                let (attempt, start, end) = request.ready_to_dispatch_span_ns.as_ref()?;
                Some(serde_json::json!({
                    "samplingRequestId": id, "physicalAttemptId": attempt,
                    "readyAtNs": u64::try_from(*start).ok()?,
                    "dispatchedAtNs": u64::try_from(*end).ok()?,
                }))
            }).collect::<Vec<_>>();
            if !rows.is_empty() || profile.model_request_history_truncated {
                evidence["samplingReadySpans"] = serde_json::json!({
                    "rows": rows, "complete": !profile.model_request_history_truncated,
                });
            }
        }
        (measurement_evidence, recovery_telemetry)
    }
}
