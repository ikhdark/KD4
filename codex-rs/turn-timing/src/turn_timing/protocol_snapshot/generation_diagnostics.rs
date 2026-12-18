//! Aggregate retained request rows when projecting a snapshot, not at generation start.

use std::collections::BTreeSet;

use codex_protocol::protocol::TurnTimingDiagnosticLatencyAggregate;
use codex_protocol::protocol::TurnTimingDiagnosticTokenAggregate;
use codex_protocol::protocol::TurnTimingGenerationPurpose;
use codex_protocol::protocol::TurnTimingGenerationPurposeAggregate;
use codex_protocol::protocol::TurnTimingProviderTokenUsage;

use super::ModelRequestTiming;
use super::public_ns;

pub(in crate::turn_timing) fn generation_owner_count(
    requests: &[ModelRequestTiming],
    purpose: TurnTimingGenerationPurpose,
) -> u32 {
    requests
        .iter()
        .filter(|request| {
            request.generation_owner
                && request.generation_purpose == Some(purpose)
        })
        .count()
        .try_into()
        .unwrap_or(u32::MAX)
}

pub(in crate::turn_timing) fn unique_generation_failure_signature_count(
    requests: &[ModelRequestTiming],
    purpose: TurnTimingGenerationPurpose,
) -> u32 {
    requests
        .iter()
        .filter(|request| {
            request.generation_owner
                && request.generation_purpose == Some(purpose)
        })
        .filter_map(|request| request.failure_fingerprint.as_deref())
        .collect::<BTreeSet<_>>()
        .len()
        .try_into()
        .unwrap_or(u32::MAX)
}

pub(in crate::turn_timing) fn wait_generations_with_same_revision_count(requests: &[ModelRequestTiming]) -> u32 {
    let mut seen = BTreeSet::new();
    requests
        .iter()
        .filter(|request| {
            request.generation_owner
                && request.generation_purpose == Some(TurnTimingGenerationPurpose::Wait)
        })
        .filter_map(|request| request.relevant_state_fingerprint.as_deref())
        .filter(|fingerprint| !seen.insert(*fingerprint))
        .count()
        .try_into()
        .unwrap_or(u32::MAX)
}

/// Coverage is based on physical transport entries, not mere registrations.
fn usage_coverage<'a>(
    requests: impl Iterator<Item = &'a ModelRequestTiming>,
) -> (u64, u64, Option<codex_protocol::protocol::TokenUsageCoverage>) {
    let mut expected = 0_u64;
    let mut observed = 0_u64;
    let mut coverage = Some(codex_protocol::protocol::TokenUsageCoverage {
        reported_receipts: Some(0),
        ..Default::default()
    });
    let mut seen = BTreeSet::new();
    for request in requests {
        let count = request.physical_attempt_count();
        expected = expected.saturating_add(count as u64);
        if count == 0 && request.token_usage.is_some() {
            // Retain legacy totals without certifying an unbound receipt.
            expected = expected.saturating_add(1);
            coverage = None;
        }
        if count != request.dispatched_attempt_ids.len() {
            coverage = None;
        }
        for id in &request.dispatched_attempt_ids {
            if id.is_empty() || !seen.insert(id.as_str()) {
                coverage = None;
                continue;
            }
            match request.usage_for_dispatched_attempt(id) {
                Some(usage) => {
                    observed = observed.saturating_add(1);
                    if let Some(receipt) = usage.coverage.as_ref().filter(|row| row.receipts == 1) {
                        if let Some(coverage) = coverage.as_mut() {
                            coverage.add_assign(receipt);
                        }
                    } else {
                        coverage = None;
                    }
                }
                None => {
                    if let Some(coverage) = coverage.as_mut() {
                        coverage.receipts = coverage.receipts.saturating_add(1);
                    }
                }
            }
        }
    }
    (expected, observed, coverage)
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
    PURPOSES
        .into_iter()
        .filter_map(|purpose| {
            let matching = requests
                .iter()
                .filter(|request| request.generation_purpose == Some(purpose))
                .collect::<Vec<_>>();
            if matching.is_empty() {
                return None;
            }
            let generations = matching
                .iter()
                .filter(|request| request.generation_owner)
                .count()
                .try_into()
                .unwrap_or(u32::MAX);
            let wait_ns = matching.iter().fold(0_u128, |total, request| {
                total.saturating_add(request.model_stream_wait_ns)
            });
            let decision_latencies = matching
                .iter()
                .filter_map(|request| request.decision_latency_ns())
                .collect::<Vec<_>>();
            let decision_latency_ns = decision_latencies
                .iter()
                .fold(0_u128, |total, value| total.saturating_add(*value));
            let tool_active_union_ns = matching.iter().fold(0_u128, |total, request| {
                total.saturating_add(request.tool_active_union_ns)
            });
            let (expected, observed, coverage) = usage_coverage(matching.iter().copied());
            let sum_usage = |value: fn(&TurnTimingProviderTokenUsage, u64) -> u64| {
                matching.iter().flat_map(|request| request.aggregate_usage())
                    .fold(0_u64, |sum, (usage, output)| sum.saturating_add(value(usage, output)))
            };
            Some(TurnTimingGenerationPurposeAggregate {
                coverage: if retained_only { None } else { coverage },
                output_excluding_reported_reasoning_tokens: if !retained_only && expected == observed {
                    matching.iter().flat_map(|request| request.aggregate_usage())
                        .try_fold(0_u64, |total, (usage, _)| total.checked_add(
                            usage.output_excluding_reported_reasoning_tokens?
                        ))
                } else {
                    None
                },
                expected_usage_count: (!retained_only).then_some(expected),
                observed_usage_count: Some(observed),
                purpose,
                generations,
                model_stream_wait_ns: public_ns(wait_ns, saturation_count),
                decision_latency_ns: public_ns(decision_latency_ns, saturation_count),
                decision_ready_requests: decision_latencies.len().try_into().unwrap_or(u32::MAX),
                tool_calls: matching.iter().fold(0_u32, |total, request| {
                    total.saturating_add(request.tool_call_count)
                }),
                tool_active_union_ns: public_ns(tool_active_union_ns, saturation_count),
                output_tokens: sum_usage(|_, output| output),
                reasoning_output_tokens: sum_usage(|usage, _| usage.reasoning_tokens),
                input_tokens: sum_usage(|usage, _| usage.input_tokens),
                cached_input_tokens: sum_usage(|usage, _| usage.cached_input_tokens),
                visible_output_tokens: sum_usage(|usage, _| usage.visible_output_tokens),
                total_tokens: sum_usage(|usage, _| usage.total_tokens),
            })
        })
        .collect()
}

pub(in crate::turn_timing) fn diagnostic_token_aggregate(
    requests: &[ModelRequestTiming],
    includes: impl Fn(&ModelRequestTiming) -> bool,
    retained_only: bool,
) -> TurnTimingDiagnosticTokenAggregate {
    let generation_ids = requests
        .iter()
        .filter(|request| {
            request.generation_owner && includes(request)
        })
        .map(|request| request.generation_index)
        .collect::<std::collections::BTreeSet<_>>();
    let (expected, observed, coverage) = usage_coverage(
        requests
            .iter()
            .filter(|request| generation_ids.contains(&request.generation_index)),
    );
    let mut aggregate = TurnTimingDiagnosticTokenAggregate {
        output_excluding_reported_reasoning_tokens: (!retained_only && expected == observed)
            .then_some(0),
        coverage: if retained_only { None } else { coverage },
        expected_usage_count: (!retained_only).then_some(expected),
        observed_usage_count: Some(observed),
        logical_generations: u32::try_from(generation_ids.len()).unwrap_or(u32::MAX),
        ..Default::default()
    };
    for (usage, _) in requests
        .iter()
        .filter(|request| generation_ids.contains(&request.generation_index))
        .flat_map(ModelRequestTiming::aggregate_usage)
    {
        aggregate.input_tokens = aggregate.input_tokens.saturating_add(usage.input_tokens);
        aggregate.cached_input_tokens = aggregate
            .cached_input_tokens
            .saturating_add(usage.cached_input_tokens);
        aggregate.output_excluding_reported_reasoning_tokens = aggregate
            .output_excluding_reported_reasoning_tokens
            .zip(usage.output_excluding_reported_reasoning_tokens)
            .and_then(|(total, tokens)| total.checked_add(tokens));
        aggregate.visible_output_tokens = aggregate
            .visible_output_tokens
            .saturating_add(usage.visible_output_tokens);
        aggregate.reasoning_tokens = aggregate
            .reasoning_tokens
            .saturating_add(usage.reasoning_tokens);
        aggregate.total_tokens = aggregate.total_tokens.saturating_add(usage.total_tokens);
    }
    aggregate
}

pub(in crate::turn_timing) fn diagnostic_latency_aggregate(
    requests: &[ModelRequestTiming],
    includes: impl Fn(&ModelRequestTiming) -> bool,
    saturation_count: &mut u32,
) -> TurnTimingDiagnosticLatencyAggregate {
    let generation_ids = requests
        .iter()
        .filter(|request| {
            request.generation_owner && includes(request)
        })
        .map(|request| request.generation_index)
        .collect::<BTreeSet<_>>();
    let matching = requests
        .iter()
        .filter(|request| generation_ids.contains(&request.generation_index))
        .collect::<Vec<_>>();
    let decision_latencies = matching
        .iter()
        .filter_map(|request| request.decision_latency_ns())
        .collect::<Vec<_>>();
    TurnTimingDiagnosticLatencyAggregate {
        logical_generations: generation_ids.len().try_into().unwrap_or(u32::MAX),
        physical_attempts: matching
            .iter()
            .fold(0_usize, |total, request| {
                total.saturating_add(request.physical_attempt_count())
            })
            .try_into()
            .unwrap_or(u32::MAX),
        model_stream_wait_ns: public_ns(
            matching.iter().fold(0_u128, |total, request| {
                total.saturating_add(request.model_stream_wait_ns)
            }),
            saturation_count,
        ),
        decision_ready_attempts: decision_latencies.len().try_into().unwrap_or(u32::MAX),
        decision_latency_ns: public_ns(
            decision_latencies
                .iter()
                .fold(0_u128, |total, value| total.saturating_add(*value)),
            saturation_count,
        ),
        tool_calls: matching.iter().fold(0_u32, |total, request| {
            total.saturating_add(request.tool_call_count)
        }),
        tool_active_union_ns: public_ns(
            matching.iter().fold(0_u128, |total, request| {
                total.saturating_add(request.tool_active_union_ns)
            }),
            saturation_count,
        ),
    }
}
