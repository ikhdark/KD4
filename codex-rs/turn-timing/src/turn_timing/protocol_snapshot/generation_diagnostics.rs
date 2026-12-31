//! Aggregate retained request rows when projecting a snapshot, not at generation start.

use std::collections::BTreeSet;

use codex_protocol::protocol::TurnTimingDiagnosticLatencyAggregate;
use codex_protocol::protocol::TurnTimingDiagnosticTokenAggregate;
use codex_protocol::protocol::TurnTimingGenerationPurpose;
use codex_protocol::protocol::TurnTimingGenerationPurposeAggregate;

use super::ModelRequestTiming;
use super::public_ns;

fn owners_for_purpose(
    requests: &[ModelRequestTiming],
    purpose: TurnTimingGenerationPurpose,
) -> impl Iterator<Item = &ModelRequestTiming> {
    requests.iter().filter(move |request| {
        request.generation_owner && request.generation_purpose == Some(purpose)
    })
}

fn selected_generations(
    requests: &[ModelRequestTiming],
    includes: impl Fn(&ModelRequestTiming) -> bool,
) -> BTreeSet<u32> {
    requests.iter()
        .filter(|request| request.generation_owner && includes(request))
        .map(|request| request.generation_index)
        .collect()
}

pub(in crate::turn_timing) fn failure_diagnosis_count(requests: &[ModelRequestTiming]) -> u32 {
    owners_for_purpose(requests, TurnTimingGenerationPurpose::FailureDiagnosis)
        .count()
        .try_into()
        .unwrap_or(u32::MAX)
}

pub(in crate::turn_timing) fn failure_signature_count(requests: &[ModelRequestTiming]) -> u32 {
    owners_for_purpose(requests, TurnTimingGenerationPurpose::FailureDiagnosis)
        .filter_map(|request| request.failure_fingerprint.as_deref())
        .collect::<BTreeSet<_>>()
        .len()
        .try_into()
        .unwrap_or(u32::MAX)
}

pub(in crate::turn_timing) fn wait_generations_with_same_revision_count(requests: &[ModelRequestTiming]) -> u32 {
    let mut seen = BTreeSet::new();
    owners_for_purpose(requests, TurnTimingGenerationPurpose::Wait)
        .filter_map(|request| request.relevant_state_fingerprint.as_deref())
        .filter(|fingerprint| !seen.insert(*fingerprint))
        .count()
        .try_into()
        .unwrap_or(u32::MAX)
}

struct UsageTotals<'a> {
    seen: BTreeSet<&'a str>,
    expected: u64,
    observed: u64,
    output: u64,
    tokens: TurnTimingDiagnosticTokenAggregate,
}

impl Default for UsageTotals<'_> {
    fn default() -> Self {
        Self {
            seen: BTreeSet::new(),
            expected: 0,
            observed: 0,
            output: 0,
            tokens: TurnTimingDiagnosticTokenAggregate {
                coverage: Some(codex_protocol::protocol::TokenUsageCoverage {
                    reported_receipts: Some(0),
                    ..Default::default()
                }),
                output_excluding_reported_reasoning_tokens: Some(0),
                ..Default::default()
            },
        }
    }
}

impl<'a> UsageTotals<'a> {
    /// Coverage excludes registrations and transport entries proven never sent.
    fn add(&mut self, request: &'a ModelRequestTiming) {
        let count = request.expected_usage_count();
        self.expected = self.expected.saturating_add(count as u64);
        if count == 0 && request.token_usage.is_some() {
            // Retain the total without certifying an unbound receipt.
            self.expected = self.expected.saturating_add(1);
            self.tokens.coverage = None;
        }
        if request.physical_attempt_count() != request.dispatched_attempt_ids.len() {
            self.tokens.coverage = None;
        }
        for id in request.usage_attempt_ids() {
            if id.is_empty() || !self.seen.insert(id.as_str()) {
                self.tokens.coverage = None;
                continue;
            }
            match request.usage_for_dispatched_attempt(id) {
                Some(usage) => {
                    self.observed = self.observed.saturating_add(1);
                    if let Some(receipt) = usage.coverage.as_ref().filter(|row| row.receipts == 1) {
                        if let Some(coverage) = self.tokens.coverage.as_mut() {
                            coverage.add_assign(receipt);
                        }
                    } else {
                        self.tokens.coverage = None;
                    }
                }
                None => {
                    if let Some(coverage) = self.tokens.coverage.as_mut() {
                        coverage.receipts = coverage.receipts.saturating_add(1);
                    }
                }
            }
        }
        // Token totals also retain usage without an attributable attempt.
        let aggregate = &mut self.tokens;
        for (usage, output) in request.aggregate_usage() {
            self.output = self.output.saturating_add(output);
            aggregate.input_tokens = aggregate.input_tokens.saturating_add(usage.input_tokens);
            aggregate.cached_input_tokens = aggregate
                .cached_input_tokens
                .saturating_add(usage.cached_input_tokens);
            aggregate.output_excluding_reported_reasoning_tokens = aggregate
                .output_excluding_reported_reasoning_tokens
                .zip(usage.output_excluding_reported_reasoning_tokens)
                .and_then(|(total, tokens)| total.checked_add(tokens));
            aggregate.reasoning_tokens = aggregate
                .reasoning_tokens
                .saturating_add(usage.reasoning_tokens);
            aggregate.total_tokens = aggregate.total_tokens.saturating_add(usage.total_tokens);
        }
    }

    fn finish(mut self, retained_only: bool) -> TurnTimingDiagnosticTokenAggregate {
        self.tokens.observed_usage_count = Some(self.observed);
        if retained_only {
            self.tokens.coverage = None;
        } else {
            self.tokens.expected_usage_count = Some(self.expected);
        }
        if retained_only || self.expected != self.observed {
            self.tokens.output_excluding_reported_reasoning_tokens = None;
        }
        self.tokens
    }
}

#[derive(Default)]
struct LatencyTotals {
    physical_attempts: usize,
    wait_ns: u128,
    decision_ready: u32,
    decision_ns: u128,
    tool_calls: u32,
    tool_active_ns: u128,
}

impl LatencyTotals {
    fn add(&mut self, request: &ModelRequestTiming) {
        self.physical_attempts = self.physical_attempts
            .saturating_add(request.physical_attempt_count());
        self.wait_ns = self.wait_ns.saturating_add(request.model_stream_wait_ns);
        if let Some(latency) = request.decision_latency_ns() {
            self.decision_ready = self.decision_ready.saturating_add(1);
            self.decision_ns = self.decision_ns.saturating_add(latency);
        }
        self.tool_calls = self.tool_calls.saturating_add(request.tool_call_count);
        self.tool_active_ns = self.tool_active_ns.saturating_add(request.tool_active_union_ns);
    }

    fn finish(self, generations: u32, saturation_count: &mut u32) -> TurnTimingDiagnosticLatencyAggregate {
        TurnTimingDiagnosticLatencyAggregate {
            logical_generations: generations,
            physical_attempts: self.physical_attempts.try_into().unwrap_or(u32::MAX),
            model_stream_wait_ns: public_ns(self.wait_ns, saturation_count),
            decision_ready_attempts: self.decision_ready,
            decision_latency_ns: public_ns(self.decision_ns, saturation_count),
            tool_calls: self.tool_calls,
            tool_active_union_ns: public_ns(self.tool_active_ns, saturation_count),
        }
    }
}

#[derive(Default)]
struct PurposeTotals<'a> {
    generations: u32,
    usage: UsageTotals<'a>,
    latency: LatencyTotals,
}

pub(in crate::turn_timing) fn purpose_aggregates(
    requests: &[ModelRequestTiming],
    saturation_count: &mut u32,
    retained_only: bool,
) -> Vec<TurnTimingGenerationPurposeAggregate> {
    const PURPOSES: [TurnTimingGenerationPurpose; 10] = [
        TurnTimingGenerationPurpose::InitialReasoning,
        TurnTimingGenerationPurpose::ImplementationDecision,
        TurnTimingGenerationPurpose::Wait,
        TurnTimingGenerationPurpose::FailureDiagnosis,
        TurnTimingGenerationPurpose::ValidationInterpretation,
        TurnTimingGenerationPurpose::Repair,
        TurnTimingGenerationPurpose::Coordination,
        TurnTimingGenerationPurpose::ArtifactContinuation,
        TurnTimingGenerationPurpose::CompactionRecovery,
        TurnTimingGenerationPurpose::TerminalCompletionReasoning,
    ];
    let mut buckets: [Option<PurposeTotals<'_>>; PURPOSES.len()] = Default::default();
    for request in requests {
        let Some(purpose) = request.generation_purpose else {
            continue;
        };
        let Some(slot) = PURPOSES.iter().position(|&value| value == purpose) else {
            continue;
        };
        let totals = buckets[slot].get_or_insert_with(PurposeTotals::default);
        if request.generation_owner {
            totals.generations = totals.generations.saturating_add(1);
        }
        totals.usage.add(request);
        totals.latency.add(request);
    }
    PURPOSES
        .into_iter()
        .zip(buckets)
        .filter_map(|(purpose, totals)| {
            let totals = totals?;
            let output_tokens = totals.usage.output;
            let usage = totals.usage.finish(retained_only);
            let latency = totals.latency.finish(totals.generations, saturation_count);
            Some(TurnTimingGenerationPurposeAggregate {
                coverage: usage.coverage,
                output_excluding_reported_reasoning_tokens: usage.output_excluding_reported_reasoning_tokens,
                expected_usage_count: usage.expected_usage_count,
                observed_usage_count: usage.observed_usage_count,
                purpose,
                generations: totals.generations,
                model_stream_wait_ns: latency.model_stream_wait_ns,
                decision_latency_ns: latency.decision_latency_ns,
                decision_ready_requests: latency.decision_ready_attempts,
                tool_calls: latency.tool_calls,
                tool_active_union_ns: latency.tool_active_union_ns,
                output_tokens,
                reasoning_output_tokens: usage.reasoning_tokens,
                input_tokens: usage.input_tokens,
                cached_input_tokens: usage.cached_input_tokens,
                total_tokens: usage.total_tokens,
            })
        })
        .collect()
}

pub(in crate::turn_timing) fn diagnostic_token_aggregate(
    requests: &[ModelRequestTiming],
    includes: impl Fn(&ModelRequestTiming) -> bool,
    retained_only: bool,
) -> TurnTimingDiagnosticTokenAggregate {
    let generation_ids = selected_generations(requests, includes);
    let mut totals = UsageTotals::default();
    for request in requests {
        if generation_ids.contains(&request.generation_index) {
            totals.add(request);
        }
    }
    let mut aggregate = totals.finish(retained_only);
    aggregate.logical_generations = generation_ids.len().try_into().unwrap_or(u32::MAX);
    aggregate
}

pub(in crate::turn_timing) fn diagnostic_latency_aggregate(
    requests: &[ModelRequestTiming],
    includes: impl Fn(&ModelRequestTiming) -> bool,
    saturation_count: &mut u32,
) -> TurnTimingDiagnosticLatencyAggregate {
    let generation_ids = selected_generations(requests, includes);
    let mut totals = LatencyTotals::default();
    for request in requests {
        if generation_ids.contains(&request.generation_index) {
            totals.add(request);
        }
    }
    totals.finish(generation_ids.len().try_into().unwrap_or(u32::MAX), saturation_count)
}
