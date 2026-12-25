//! Stores the finished timing record durably with its derived profile.

use std::time::Duration;

use codex_protocol::protocol::TurnTiming;
use sha2::Digest;
use sha2::Sha256;

use super::super::wall_clock;

/// Adds the derived `wallClockProfile` to a terminal record's existing
/// `performanceObservations`, after its accepted-final tail is attached.
/// Checkpoints and records without that object are left unchanged.
pub fn attach_wall_clock_profile(timing: &mut TurnTiming) {
    if timing
        .activity_timeline
        .as_ref()
        .is_none_or(|timeline| timeline.tail_unknown)
        || !timing
            .performance_observations
            .as_ref()
            .is_some_and(serde_json::Value::is_object)
    {
        return;
    }
    let profile = wall_clock::snapshot(timing);
    if let Some(observations) = timing
        .performance_observations
        .as_mut()
        .and_then(serde_json::Value::as_object_mut)
    {
        observations.insert("wallClockProfile".to_owned(), profile);
    }
}

/// Reuse the authenticated, bounded artifact store instead of inventing a
/// second side-file lifecycle. Keep inline evidence if durable retention fails.
pub async fn retain_turn_timing_details(
    timing: TurnTiming,
    codex_home: &std::path::Path,
    thread_id: &str,
) -> TurnTiming {
    // The final request may complete after the last sampling checkpoint. Keep
    // the bounded terminal history and its real eviction flag so readers can
    // reconcile checkpoints without losing terminal usage and stream metrics.
    if timing
        .tool_calls
        .iter()
        .all(|call| call.lifecycle_events.is_empty() && call.timer_waits.is_empty())
    {
        return timing;
    }
    let Ok(bytes) = serde_json::to_vec(&timing.tool_calls) else {
        return timing;
    };
    // Small diagnostics already fit inline. A redundant cache write can start
    // a cold whole-store inventory and outlive this function's bounded wait,
    // delaying CLI shutdown even though the complete inline evidence was kept.
    if bytes.len() <= codex_tool_artifacts::LAZY_RAW_OUTPUT_ARTIFACT_THRESHOLD_BYTES {
        return timing;
    }
    let codex_home = codex_home.to_path_buf();
    let thread_id = thread_id.to_string();
    // Retain creation ownership if storage outlives terminal delivery. In
    // particular, do not cancel between creating a file and retention cleanup.
    let artifact = tokio::spawn(async move {
        let codex_tool_artifacts::RawOutputArtifact::Stored {
            id,
            bytes: stored_bytes,
            finalized: true,
            truncated: false,
            ..
        } = codex_tool_artifacts::create_raw_output_artifact(&codex_home, &thread_id, &bytes).await
        else {
            return None;
        };
        if u64::try_from(bytes.len()).ok() != Some(stored_bytes) {
            return None;
        }
        let sha256 = tokio::task::spawn_blocking(move || hex::encode(Sha256::digest(&bytes)))
            .await.ok()?;
        Some(serde_json::json!({
            "schema_version": 1,
            "artifact_id": id.to_string(),
            "owner_thread_id": thread_id,
            "bytes": stored_bytes,
            "sha256": sha256,
        }))
    });
    let mut timing = timing;
    if let Ok(Ok(Some(receipt))) = tokio::time::timeout(TURN_TIMING_STORAGE_TIMEOUT, artifact).await {
        timing.tool_call_details_artifact_id = receipt["artifact_id"].as_str().map(str::to_owned);
        timing.measurement_evidence.get_or_insert_with(|| serde_json::json!({"schemaVersion":1}))
            ["toolCallDetails"] = receipt;
        for call in &mut timing.tool_calls {
            call.lifecycle_events.clear();
            call.timer_waits.clear();
        }
    }
    timing
}

const TURN_TIMING_STORAGE_TIMEOUT: Duration = Duration::from_millis(100);
