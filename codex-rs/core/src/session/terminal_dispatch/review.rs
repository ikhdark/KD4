//! Bounded turn-local index into terminal timing. No new inference, raw text,
//! duplicate protocol envelopes or synthesized semantic verdicts.
use codex_protocol::protocol::TurnTiming;
use codex_protocol::protocol::TurnTimingToolCallSource;
use codex_turn_timing::CausalAgentKind;
use codex_turn_timing::NativeOperationOutcome;
use codex_turn_timing::ToolDispatchOutcome;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};

fn rows(inventory: &Value) -> Option<&[Value]> {
    inventory["rows"].as_array().map(Vec::as_slice)
}

fn cache(timing: &TurnTiming) -> Value {
    let mut keys = BTreeSet::new();
    let mut keyed = 0;
    let mut attempts = BTreeSet::new();
    let mut measured = 0;
    let mut input = Some(0u64);
    let mut cached = Some(0u64);
    for request in &timing.model_requests {
        if let Some(key) = &request.prompt_cache_key_fingerprint {
            keys.insert(key);
            keyed += 1;
        }
        // token_usage is a compatibility copy of one attempt, not an
        // additional receipt. Never impute cache misses for absent receipts.
        for id in &request.physical_attempt_ids {
            if !attempts.insert(id) {
                continue;
            }
            let Some(usage) = request.token_usage_by_attempt.get(id) else {
                continue;
            };
            if usage.coverage.is_some_and(|c| {
                !c.saturated
                    && c.invalid_receipts == 0
                    && c.receipts > 0
                    && c.reported_receipts == Some(c.receipts)
                    && c.input_tokens == c.receipts
                    && c.cached_input_tokens == c.receipts
            }) && usage.cached_input_tokens <= usage.input_tokens
            {
                measured += 1;
                input = input.and_then(|n| n.checked_add(usage.input_tokens));
                cached = cached.and_then(|n| n.checked_add(usage.cached_input_tokens));
            }
        }
    }
    json!({
        "keyedRequestRows":keyed, "distinctKeys":keys.len(),
        "retainedAttemptIds":attempts.len(), "measuredAttempts":measured,
        "measuredInputTokens":input.filter(|_| measured > 0),
        "measuredCachedTokens":cached.filter(|_| measured > 0),
        "basis":"paired provider input/cache receipts only; not subscription charges"
    })
}

fn retrieval(inventory: &Value) -> Option<Value> {
    let reads = rows(inventory)?;
    let mut resources = BTreeSet::new();
    let mut deliveries = HashSet::new();
    let mut exact = 0;
    for read in reads {
        if let (Some(resource), Some(content), Some(ranges)) = (
            read["resourceId"].as_str(),
            read["contentSha256"].as_str(),
            read["ranges"]
                .as_array()
                .filter(|ranges| !ranges.is_empty()),
        ) {
            resources.insert(resource);
            deliveries.insert((resource, content, ranges));
            exact += 1;
        }
    }
    Some(json!({
        "complete":inventory["complete"], "attempts":inventory["actualCount"],
        "failedRows":reads.iter().filter(|r| r["outcome"] == NativeOperationOutcome::Failed.as_str()).count(),
        "nonemptyRangeRows":exact, "distinctResources":resources.len(),
        "repeatRangeRows":exact - deliveries.len(),
        "basis":"same resource, content and ordered ranges; not relevance or avoidability"
    }))
}

fn checks(timing: &TurnTiming, operations: &Value) -> Value {
    let validations = &operations["executedValidations"];
    let mut commands = BTreeMap::new();
    for row in rows(&operations["commandInventory"]).unwrap_or_default() {
        if let Some(id) = row["callId"].as_str() {
            commands
                .entry(id)
                .and_modify(|v| *v = None)
                .or_insert(Some(row));
        }
    }
    let retained = rows(validations).map(|checks| {
        let mut identities = BTreeSet::new();
        let mut joined = 0;
        for check in checks {
            let Some(command) = check["callId"]
                .as_str()
                .and_then(|id| commands.get(id))
                .copied()
                .flatten()
            else {
                continue;
            };
            if command["effectiveInputKnown"] == true
                && let (Some(input), Some(state), Some(config)) = (
                    command["observedInputSha256"].as_str(),
                    command["observedStateSha256"].as_str(),
                    command["configurationSha256"].as_str(),
                )
            {
                identities.insert((input, state, config));
                joined += 1;
            }
        }
        json!({
            "complete":validations["complete"], "rows":checks.len(),
            "zeroExit":checks.iter().filter(|r| r["exitCode"] == 0).count(),
            "unknownExit":checks.iter().filter(|r| !r["exitCode"].is_number()).count(),
            "observedIdentityRows":joined, "repeatObservedIdentity":joined - identities.len(),
        })
    });
    json!({
        "executed":timing.counters.executed_validation_count, "exits":retained,
        "scope":codex_verification::assurance::EvidenceScope::CheckOnly,
        "basis":"operations.executedValidations by callId; neither identity nor zero exit verifies behavior"
    })
}

fn results(timing: &TurnTiming, inventory: &Value) -> Option<Value> {
    let outputs = rows(inventory)?;
    let direct: BTreeSet<_> = timing
        .tool_calls
        .iter()
        .filter(|call| call.source == TurnTimingToolCallSource::Direct)
        .map(|call| call.execution_id.0.as_str())
        .collect();
    let mut bodies = BTreeSet::new();
    let mut measured = 0;
    let mut patches = 0;
    let mut exact = 0;
    let mut added = 0u64;
    let mut removed = 0u64;
    for output in outputs {
        if let Some(hash) = output["outputBodySha256"].as_str()
            && output["executionId"]
                .as_str()
                .is_some_and(|id| direct.contains(id))
        {
            bodies.insert(hash);
            measured += 1;
        }
        if let Some(patch) = output.get("patch") {
            patches += 1;
            if patch["changesExact"] == true
                && let (Some(inserted), Some(deleted)) = (
                    patch["insertedLines"].as_u64(),
                    patch["removedLines"].as_u64(),
                )
            {
                exact += 1;
                added = added.saturating_add(inserted);
                removed = removed.saturating_add(deleted);
            }
        }
    }
    Some(json!({
        "outputInventoryComplete":inventory["complete"], "directExecutions":direct.len(),
        "measuredDirectBodies":measured, "repeatDirectBodies":measured - bodies.len(),
        "basis":"output JSON before caller display, excluding call ID; not prompt exposure",
        "patchReceipts":patches, "exactPatchReceipts":exact,
        "exactSectionInsertions":(exact > 0).then_some(added),
        "exactSectionDeletions":(exact > 0).then_some(removed),
        "editBasis":"outputs.rows.patch; not net file churn or proof of unnecessary generation"
    }))
}

pub(super) fn snapshot(timing: &TurnTiming, outcome: &str, turn: &str) -> Value {
    let evidence = timing.measurement_evidence.as_ref().unwrap_or(&Value::Null);
    let counters = &timing.counters;
    let agents = &evidence["causalAgents"];
    let children = rows(agents).map(|rows| {
        let sessions: BTreeSet<_> = rows
            .iter()
            .filter(|r| r["kind"] == CausalAgentKind::Spawn.as_str())
            .filter_map(|r| r["childSession"].as_str())
            .collect();
        json!({
            "complete":agents["complete"], "distinctSpawns":sessions.len(),
            "sampleSessionIds":sessions.iter().take(8).collect::<Vec<_>>(),
            "basis":"join child rollouts by session; parent time excludes child totals"
        })
    });
    let patches: Vec<_> = timing
        .tool_calls
        .iter()
        .filter(|c| {
            c.tool_name
                .strip_prefix("functions.")
                .unwrap_or(&c.tool_name)
                == "apply_patch"
        })
        .collect();
    let first = patches.iter().filter_map(|c| c.generation_index).min();
    let assessment = timing.completion_assessment.as_ref();
    let disposition = assessment.and_then(|a| a.task_disposition.as_ref());
    json!({
        "schemaVersion":2, "turnId":turn, "outcome":outcome,
        "scope":"single turn; retained rows only; null = unavailable; observations are not waste or acceptance verdicts",
        "profileValid":timing.profile_valid, "classificationComplete":timing.classification_complete,
        "modelOnlyNs":timing.exclusive.model_only_ns, "elapsedNs":timing.inclusive_duration_ns,
        "requestRows":timing.model_requests.len(), "historyTruncated":timing.model_request_history_truncated,
        "toolRows":timing.tool_calls.len(), "toolOverflow":timing.tool_call_timing_overflow,
        "toolClosureComplete":timing.tool_closure.measurement_available.then_some(timing.tool_closure.complete),
        "inference":{
            "logicalGenerations":counters.logical_generation_count, "retries":counters.model_retry_count,
            "toolContinuations":counters.generations_by_reason.tool_continuation,
            "observationalNonprogress":timing.observational_nonprogress_latency.logical_generations,
            "necessityComplete":timing.recovery_telemetry.as_ref().and_then(|v| v.get("necessity_complete")),
        },
        "implementation":{
            "patchCalls":patches.len(), "firstPatchGeneration":first,
            "firstGenerationCalls":first.map(|g| patches.iter().filter(|c| c.generation_index == Some(g)).count()),
            "firstGenerationSuccessfulCalls":first.map(|g| patches.iter()
                .filter(|c| c.generation_index == Some(g) && c.outcome.as_deref() == Some(ToolDispatchOutcome::Success.as_str())).count()),
            "repairGenerations":counters.generations_by_purpose.repair,
            "basis":"toolCalls by generation; semantic first-attempt correctness requires grading"
        },
        "retrieval":retrieval(&evidence["operations"]["readInventory"]),
        "context":{
            "publishedRetirements":rows(&evidence["contextRetirements"]).map(|r|
                r.iter().filter(|e| e["facts"]["published"] == true).count()),
            "retirementsComplete":evidence["contextRetirements"]["complete"],
            "artifactRecoveryAttempts":evidence["artifactRecoveries"]["actualCount"],
            "truncations":counters.tool_output_truncation_count,
        },
        "resultsAndEdits":results(timing, &evidence["outputs"]),
        "completion":{
            "requestState":disposition.map(|d| &d.request_state),
            "terminalAction":disposition.map(|d| &d.terminal_action),
            "failedChecks":assessment.map(|a| a.failed_checks.len()),
            "verificationGaps":assessment.map(|a| a.verification_gaps.len()),
        },
        "checks":checks(timing, &evidence["operations"]),
        "cache":cache(timing), "subagents":children,
    })
}
