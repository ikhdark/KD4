use std::collections::HashMap;
use std::collections::HashSet;
use std::hash::Hash;

pub(crate) use codex_conversation::context::TurnAborted;
use codex_conversation::context::append_retained_work;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::TokenCountEvent;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::ToolExecutionId;
use codex_protocol::protocol::TurnTiming;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_protocol::protocol::TurnTimingModelRequest;
use codex_protocol::protocol::TurnTimingToolCall;
use codex_protocol::timing::TurnTimingBlockingInterval;
use codex_protocol::timing::TurnTimingTimeline;

/// Recover only recorded evidence. Missing timestamps and incomplete requests
/// remain unknown; this must never masquerade as a complete terminal profile.
pub(crate) fn lost_turn_recovery(items: &[RolloutItem], start: usize) -> (String, TurnTiming) {
    // Timing belongs to the exact unfinished turn, not the replayed prefix.
    let mut timing = TurnTiming {
        schema_version: crate::turn_timing::TIMING_SCHEMA_VERSION,
        ..TurnTiming::default()
    };
    let mut rows = TimingRows::default();
    let mut timing_observed_at = None;
    let mut usage_by_sampling: HashMap<&str, HashMap<&str, &TokenUsage>> = HashMap::new();
    fn collect_usage<'a>(
        usage_by_sampling: &mut HashMap<&'a str, HashMap<&'a str, &'a TokenUsage>>,
        event: &'a TokenCountEvent,
    ) {
        // Aggregate totals (including compaction) never establish ownership.
        if let Some(receipt) = &event.sampling_attempt {
            usage_by_sampling
                .entry(&receipt.sampling_request_id)
                .or_default()
                .entry(&receipt.physical_attempt_id)
                .or_insert(&receipt.usage);
        }
    }
    let mut items = items[start..].iter();
    let mut selected_last_full = false;
    while let Some(item) = items.next() {
        match item {
            RolloutItem::EventMsg(EventMsg::TurnStarted(value)) => {
                timing.started_at_unix_ms =
                    value.started_at.and_then(|value| value.checked_mul(1_000));
            }
            RolloutItem::SamplingBoundary(value) => {
                if let Some(observation) = &value.timing_checkpoint {
                    if !observation.incremental && !selected_last_full {
                        selected_last_full = true;
                        let remaining = items.as_slice();
                        if let Some(last_full) = remaining.iter().rposition(|item| {
                            matches!(item, RolloutItem::SamplingBoundary(boundary)
                                if boundary.timing_checkpoint.as_ref().is_some_and(|checkpoint| !checkpoint.incremental))
                        }) {
                            // A later full snapshot replaces all prior timing but
                            // may reference a token receipt recorded before it.
                            for item in &remaining[..last_full] {
                                if let RolloutItem::EventMsg(EventMsg::TokenCount(event)) = item {
                                    collect_usage(&mut usage_by_sampling, event);
                                }
                            }
                            items = remaining[last_full..].iter();
                            continue;
                        }
                    }
                    let mut latest = observation.timing.as_ref().clone();
                    if observation.incremental {
                        latest.counters.logical_generation_count = latest
                            .counters
                            .logical_generation_count
                            .max(timing.counters.logical_generation_count);
                        latest.counters.model_request_count = latest
                            .counters
                            .model_request_count
                            .max(timing.counters.model_request_count);
                    } else {
                        rows = TimingRows::default();
                    }
                    rows.checkpoint(&mut latest, observation.incremental);
                    timing = latest;
                    timing_observed_at = Some(observation.observed_at_unix_ms);
                }
                rows.requests
                    .get_or_insert(RequestKey::Sampling(value.sampling_request_id.clone()))
                    .observe_boundary(&value.sampling_request_id, &value.physical_attempt_id);
            }
            RolloutItem::EventMsg(EventMsg::TokenCount(event)) => {
                collect_usage(&mut usage_by_sampling, event);
            }
            _ => {}
        }
    }
    rows.finish(&mut timing);
    for row in &mut timing.model_requests {
        if let Some(receipts) = row
            .sampling_request_id
            .as_deref()
            .and_then(|id| usage_by_sampling.get(id))
        {
            for id in &row.physical_attempt_ids {
                if let Some(&usage) = receipts.get(id.as_str()) {
                    row.token_usage_by_attempt
                        .entry(id.clone())
                        .or_insert_with(|| usage.into());
                }
            }
            if let Some((id, receipt)) = row.physical_attempt_ids.iter().rev().find_map(|id| {
                row.token_usage_by_attempt.get(id).map(|receipt| (id, receipt))
            })
                && row.token_usage_physical_attempt_id.as_ref() != Some(id)
            {
                row.token_usage_physical_attempt_id = Some(id.clone());
                row.token_usage = Some(receipt.clone());
                if let Some(usage) = receipts.get(id.as_str()) {
                    row.output_tokens = u64::try_from(usage.output_tokens).unwrap_or_default();
                    row.reasoning_output_tokens = receipt.reasoning_tokens;
                }
            }
        }
    }
    let observed_attempts = timing
        .model_requests
        .iter()
        .filter(|request| request.dispatch_ms.is_some())
        .count() as u32;
    timing.counters.model_request_count =
        timing.counters.model_request_count.max(observed_attempts);
    timing.profile_valid = false;
    timing.classification_complete = false;
    timing.completed_at_unix_ms = None;
    let mut notice = match timing_observed_at {
        Some(observed_at) => format!(
            "Recovered partial timing includes recorded phase totals through Unix millisecond {observed_at}, plus retained sampling identities and any attributable token usage. Those totals are only the observed prefix, not the final duration. The tail after that checkpoint and process-loss time remain unknown; this is not a valid complete timing profile."
        ),
        None => String::from(
            "Recovered partial timing contains only retained request evidence. Duration, completion time, and unrecorded phases remain unknown; this is not a valid complete timing profile.",
        ),
    };
    notice.push_str(
        "\n\nIn flight at the last retained timing checkpoint (not a crash-time inventory):",
    );
    notice.push_str(" Logical-generation totals come only from retained checkpoints; without one they remain unknown (the zero counter is not proof of no generations). Reconstructed request counters are observed lower bounds, not complete lifetime counts.");
    append_in_flight_calls(&mut notice, &timing.tool_calls);
    notice.push_str("\nCheckpoints are written at model requests. Calls started after the last checkpoint, including the final step, may be absent; listed calls may have finished afterward. Reuse retained results before repeating work.");
    (notice, timing)
}

/// Extend the generated process-loss marker using the surviving model history
/// and review-aware plan, not the append-only rollout.
pub(crate) fn append_replayed_work(
    marker: &mut ResponseItem,
    history: &[ResponseItem],
    plan: Option<&codex_protocol::plan_tool::UpdatePlanArgs>,
) {
    let ResponseItem::Message { content, .. } = marker else {
        return;
    };
    let Some(ContentItem::InputText { text: notice }) = content.last_mut() else {
        return;
    };
    let checkpoint = history.iter().rev().find_map(|item| match item {
        ResponseItem::Message { role, content, .. } if role == "developer" => {
            content.iter().rev().find_map(|part| match part {
                ContentItem::InputText { text }
                    if text.starts_with("<completed_phase_checkpoint>")
                        && !crate::tool_history::is_pressure_retirement_checkpoint_text(text) =>
                {
                    Some(text.as_str())
                }
                _ => None,
            })
        }
        _ => None,
    });
    let plan = plan.and_then(|value| serde_json::to_string(value).ok());
    append_retained_work(notice, checkpoint, plan.as_deref());
}

fn append_in_flight_calls(notice: &mut String, calls: &[TurnTimingToolCall]) {
    const MAX_INLINE_CALLS: usize = 24;
    const MAX_INLINE_BYTES: usize = 4_096;
    const MAX_ROW_SOURCE_BYTES: usize = 512;
    let mut in_flight = 0;
    let mut shown = 0;
    let mut remaining_bytes = MAX_INLINE_BYTES;
    let mut inline_full = false;
    for call in calls {
        let handler_running =
            call.handler_entry_at_ms.is_some() && call.handler_exit_at_ms.is_none();
        let process_running =
            call.process_spawned_at_ms.is_some() && call.process_exited_at_ms.is_none();
        if !handler_running && !process_running {
            continue;
        }
        in_flight += 1;
        if inline_full || shown == MAX_INLINE_CALLS {
            continue;
        }
        // Keep exact actionable identifiers. Skip oversized rows before JSON
        // serialization rather than sending truncated, unusable lookup keys.
        let source_bytes = call.call_id.len()
            + call.tool_name.len()
            + call.parent_call_id.as_ref().map_or(0, String::len)
            + call.parent_cell_id.as_ref().map_or(0, String::len);
        if source_bytes > MAX_ROW_SOURCE_BYTES {
            continue;
        }
        let row = serde_json::json!({
            "call_id": call.call_id, "tool": call.tool_name,
            "parent_call_id": call.parent_call_id, "cell_id": call.parent_cell_id,
            "handler_in_flight": handler_running, "process_in_flight": process_running,
        })
        .to_string();
        if row.len() >= remaining_bytes {
            inline_full = true;
            continue;
        }
        notice.push('\n');
        notice.push_str(&row);
        remaining_bytes -= row.len() + 1;
        shown += 1;
    }
    if in_flight == 0 {
        notice.push_str(" none recorded; this is not proof that no work was running.");
    } else if in_flight != shown {
        use std::fmt::Write;
        let _ = write!(
            notice,
            "\nShowing {shown} of {in_flight} recorded calls; {} omitted from this notice. Complete retained rows remain in the aborted turn's rollout timing.",
            in_flight - shown,
        );
    }
}

#[derive(Default)]
struct TimingRows {
    requests: IndexedRows<RequestKey, RecoveredRequest>,
    tool_calls: IndexedRows<(String, ToolExecutionId), TurnTimingToolCall>,
    receipts: IndexedRows<String, TurnTimingDeterministicContinuationReceipt>,
    blocking_intervals: IndexedRows<u64, TurnTimingBlockingInterval>,
    timeline: Option<TurnTimingTimeline>,
}

impl TimingRows {
    fn checkpoint(&mut self, timing: &mut TurnTiming, incremental: bool) {
        for request in std::mem::take(&mut timing.model_requests) {
            if let Some(id) = &request.sampling_request_id {
                self.requests
                    .get_or_insert(RequestKey::Sampling(id.clone()))
                    .checkpoint(request);
            } else {
                let key = RequestKey::LegacyGeneration(request.generation_index);
                if incremental {
                    self.requests.get_or_insert(key).checkpoint(request);
                } else {
                    self.requests
                        .push_snapshot(key, RecoveredRequest::from_checkpoint(request));
                }
            }
        }
        // Detailed legacy checkpoints can reuse a wire ID in a later generation.
        // Preserve those executions separately and keep the legacy fallback.
        self.tool_calls.merge(
            std::mem::take(&mut timing.tool_calls),
            |call| (call.call_id.clone(), call.execution_id.clone()),
            incremental,
        );
        self.receipts.merge(
            std::mem::take(&mut timing.deterministic_continuation_receipts),
            TurnTimingDeterministicContinuationReceipt::wire_identity,
            incremental,
        );

        let Some(mut timeline) = timing.activity_timeline.take() else {
            // Omission in a sparse update is not a revocation. A full
            // checkpoint has already reset this state.
            return;
        };
        if let Some(previous) = self.timeline.take() {
            let mut intervals = previous.intervals;
            if let Some(first) = timeline.intervals.first() {
                intervals.truncate(
                    intervals.partition_point(|interval| interval.start_ns < first.start_ns),
                );
            }
            intervals.append(&mut timeline.intervals);
            timeline.intervals = intervals;
            if let Some(earlier) = previous.blocking {
                if let Some(blocking) = timeline.blocking.as_mut() {
                    let mut dependencies = earlier.dependencies;
                    dependencies.append(&mut blocking.dependencies);
                    blocking.dependencies = dependencies;
                    blocking.dropped_intervals =
                        earlier.dropped_intervals.max(blocking.dropped_intervals);
                    blocking.dropped_dependencies = earlier
                        .dropped_dependencies
                        .max(blocking.dropped_dependencies);
                } else {
                    timeline.blocking = Some(earlier);
                }
            }
        }
        if let Some(blocking) = timeline.blocking.as_mut() {
            // Updated waits replace by ID; dependency edges are append-only
            // and may legitimately repeat.
            self.blocking_intervals.merge(
                std::mem::take(&mut blocking.intervals),
                |interval| interval.id,
                incremental,
            );
        }
        self.timeline = Some(timeline);
    }

    fn finish(self, timing: &mut TurnTiming) {
        timing.model_requests = self
            .requests
            .rows
            .into_iter()
            .map(|entry| entry.row)
            .collect();
        timing.tool_calls = self.tool_calls.rows;
        timing.deterministic_continuation_receipts = self.receipts.rows;
        timing.activity_timeline = self.timeline;
        if let Some(blocking) = timing
            .activity_timeline
            .as_mut()
            .and_then(|timeline| timeline.blocking.as_mut())
        {
            blocking.intervals = self.blocking_intervals.rows;
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
enum RequestKey {
    Sampling(String),
    LegacyGeneration(u32),
}

#[derive(Default)]
struct RecoveredRequest {
    row: TurnTimingModelRequest,
    attempt_ids: HashSet<String>,
    has_checkpoint: bool,
}

impl RecoveredRequest {
    fn from_checkpoint(row: TurnTimingModelRequest) -> Self {
        let attempt_ids = row.physical_attempt_ids.iter().cloned().collect();
        Self {
            row,
            attempt_ids,
            has_checkpoint: true,
        }
    }

    fn checkpoint(&mut self, mut row: TurnTimingModelRequest) {
        if !self.has_checkpoint && !self.row.physical_attempt_ids.is_empty() {
            // Upgrade a marker-only row in place when its detail arrives.
            // Preserve marker order and append any newly known attempts.
            let mut attempts = std::mem::take(&mut self.row.physical_attempt_ids);
            attempts.extend(
                row.physical_attempt_ids
                    .into_iter()
                    .filter(|attempt| self.attempt_ids.insert(attempt.clone())),
            );
            row.physical_attempt_ids = attempts;
        }
        // Subsequent detailed rows are authoritative, including the
        // producer's bounded retention and eviction of older attempt detail.
        *self = Self::from_checkpoint(row);
    }

    fn observe_boundary(&mut self, sampling: &str, attempt: &str) {
        // A sampling identity is not a logical-generation observation.
        if self.row.sampling_request_id.is_none() {
            self.row.sampling_request_id = Some(sampling.to_owned());
        }
        if !self.attempt_ids.contains(attempt) {
            self.attempt_ids.insert(attempt.to_owned());
            self.row.physical_attempt_ids.push(attempt.to_owned());
        }
    }
}

/// Keep first-observed output order without scanning the retained collection
/// (or rebuilding its index) every time a sparse observation arrives.
struct IndexedRows<K, V> {
    index: HashMap<K, usize>,
    rows: Vec<V>,
}

impl<K, V> Default for IndexedRows<K, V> {
    fn default() -> Self {
        Self {
            index: HashMap::new(),
            rows: Vec::new(),
        }
    }
}

impl<K: Eq + Hash, V> IndexedRows<K, V> {
    fn get_or_insert(&mut self, key: K) -> &mut V
    where
        V: Default,
    {
        let position = *self.index.entry(key).or_insert_with(|| {
            let position = self.rows.len();
            self.rows.push(V::default());
            position
        });
        &mut self.rows[position]
    }

    fn push_snapshot(&mut self, key: K, value: V) {
        // Legacy full snapshots retained duplicate fallback identities. On
        // later sparse updates use the first row, matching the old lookup.
        self.index.entry(key).or_insert(self.rows.len());
        self.rows.push(value);
    }

    fn merge(&mut self, updates: Vec<V>, key: impl Fn(&V) -> K, incremental: bool) {
        for update in updates {
            let key = key(&update);
            if incremental {
                match self.index.entry(key) {
                    std::collections::hash_map::Entry::Occupied(entry) => {
                        self.rows[*entry.get()] = update;
                    }
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(self.rows.len());
                        self.rows.push(update);
                    }
                }
            } else {
                self.push_snapshot(key, update);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::lost_turn_recovery;
    use codex_protocol::protocol::EventMsg;
    use codex_protocol::protocol::RolloutItem;
    use codex_protocol::protocol::SamplingAttemptUsageReceipt;
    use codex_protocol::protocol::SamplingBoundaryItem;
    use codex_protocol::protocol::SamplingTimingCheckpoint;
    use codex_protocol::protocol::TokenCountEvent;
    use codex_protocol::protocol::TokenUsage;
    use codex_protocol::protocol::TurnTiming;
    use codex_protocol::protocol::TurnTimingModelRequest;

    fn checkpoint(id: &str, incremental: bool, observed_at_unix_ms: i64) -> RolloutItem {
        RolloutItem::SamplingBoundary(SamplingBoundaryItem {
            sampling_request_id: id.into(),
            physical_attempt_id: id.into(),
            workspace_freshness_notices: Vec::new(),
            turn_id: None,
            unresolved_context: false,
            timing_checkpoint: Some(SamplingTimingCheckpoint {
                timing: Box::new(TurnTiming {
                    model_requests: vec![TurnTimingModelRequest {
                        sampling_request_id: Some(id.into()),
                        physical_attempt_ids: vec![id.into()],
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                incremental,
                observed_at_unix_ms,
                tail_unknown: true,
                runtime_identity: Default::default(),
                harness_build: None,
            }),
        })
    }

    fn token_receipt(id: &str, output_tokens: i64) -> RolloutItem {
        RolloutItem::EventMsg(EventMsg::TokenCount(TokenCountEvent {
            info: None,
            rate_limits: None,
            sampling_attempt: Some(SamplingAttemptUsageReceipt {
                sampling_request_id: id.into(),
                physical_attempt_id: id.into(),
                usage: TokenUsage {
                    output_tokens,
                    ..Default::default()
                },
            }),
        }))
    }

    #[test]
    fn later_full_timing_keeps_preceding_receipts_but_not_superseded_rows() {
        let items = [
            token_receipt("kept", 1),
            checkpoint("superseded", /*incremental*/ false, 1),
            token_receipt("kept", 5),
            checkpoint("also-superseded", /*incremental*/ true, 2),
            checkpoint("kept", /*incremental*/ false, 3),
            token_receipt("kept", 10),
            checkpoint("sparse", /*incremental*/ true, 4),
        ];
        let (notice, timing) = lost_turn_recovery(&items, /*start*/ 1);
        assert!(notice.contains("Unix millisecond 4"));
        assert_eq!(timing.model_requests.len(), 2);
        assert_eq!(
            timing.model_requests[0].sampling_request_id.as_deref(),
            Some("kept")
        );
        assert_eq!(timing.model_requests[0].output_tokens, 5);
        assert_eq!(
            timing.model_requests[1].sampling_request_id.as_deref(),
            Some("sparse")
        );
    }

    #[test]
    fn only_sparse_timing_keeps_all_observed_rows() {
        let items = [
            checkpoint("before-turn", /*incremental*/ false, 1),
            checkpoint("first", /*incremental*/ true, 2),
            checkpoint("second", /*incremental*/ true, 3),
        ];
        let (notice, timing) = lost_turn_recovery(&items, /*start*/ 1);
        assert!(notice.contains("Unix millisecond 3"));
        let ids = timing
            .model_requests
            .iter()
            .map(|row| row.sampling_request_id.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(ids, [Some("first"), Some("second")]);
    }
}
