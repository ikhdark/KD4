//! A boundary or a saved request body proves preparation, not transport entry.
//! Terminal owner timing is authoritative; incremental checkpoint arrays are
//! deltas and must not be summed with each other or with the terminal profile.

use super::*;

#[derive(Default)]
pub(super) struct Timing {
    attempts: BTreeMap<(String, String), Attempt>,
    pub(super) clocks: BTreeMap<String, Clock>,
}

pub(super) struct Clock {
    pub(super) domain: String,
    pub(super) origin: u64,
    pub(super) epoch: i64,
}

#[derive(Default)]
struct Attempt {
    logical: String,
    prepared: Value,
    first_marker: Option<At>,
    late_end: Option<(At, i64, String)>,
    dispatch: Option<(At, Value)>,
    conflict: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    GateAdmission,
    ResourceContention,
    SamplingBlock,
}

fn offset(epoch: i64, ms: Option<u64>) -> Option<i64> {
    epoch.checked_add(i64::try_from(ms?).ok()?)
}

fn seconds(s: &Value) -> Option<u64> {
    // Owner seconds came from integer nanoseconds. Recover that precision
    // before truncating to the same millisecond boundary as dispatchMs.
    let ns = (s.as_f64()? * 1e9).round();
    (0.0..u64::MAX as f64)
        .contains(&ns)
        .then_some(ns as u64 / 1_000_000)
}

impl Timing {
    fn attempt(
        &mut self,
        at: At,
        turn: &str,
        logical: &str,
        physical: &str,
        report: &mut Report,
    ) -> Option<&mut Attempt> {
        if turn.is_empty() || physical.is_empty() || logical.is_empty() {
            report.gap(at, "missing_attempt_identity", physical);
            return None;
        }
        let attempt = self
            .attempts
            .entry((turn.to_owned(), physical.to_owned()))
            .or_default();
        if !attempt.logical.is_empty() && attempt.logical != logical {
            report.gap(at, "conflicting_attempt_owner", physical);
            attempt.conflict = true;
            return None;
        }
        attempt.logical = logical.to_owned();
        Some(attempt)
    }

    fn clock(&mut self, at: At, turn: &str, t: &Value, report: &mut Report) {
        let timeline = &t["activityTimeline"];
        if let (Some(domain), Some(origin), Some(epoch)) = (
            id(&timeline["clockDomainId"]),
            timeline["startedAtNs"].as_u64(),
            t["startedAtUnixMs"].as_i64(),
        ) {
            let value = self.clocks.entry(turn.to_owned()).or_insert_with(|| Clock {
                domain: domain.to_owned(),
                origin,
                epoch,
            });
            if value.domain != domain || value.origin != origin || value.epoch != epoch {
                report.gap(at, "conflicting_turn_clock", turn);
                value.domain.clear();
            }
        }
    }

    pub(super) fn marker(&mut self, at: At, kind: &str, p: &Value, report: &mut Report) {
        let turn = key(&p["turn_id"]);
        let checkpoint = &p["timing_checkpoint"];
        let capture = &p["capture"];
        let physical = key(&p["physical_attempt_id"]);
        let label = if kind == "sampling_boundary" {
            self.clock(at, turn, &checkpoint["timing"], report);
            "sampling_boundary"
        } else if capture["marker"] == "pre_send_marker_v1" {
            "pre_send"
        } else {
            "retained_body"
        };
        report.count(label);
        let Some(attempt) =
            self.attempt(at, turn, key(&p["sampling_request_id"]), physical, report)
        else {
            return;
        };
        if !attempt.prepared[label].is_null() {
            report.gap(at, "duplicate_request_marker", physical);
            return;
        }
        attempt.first_marker.get_or_insert(at);
        attempt.prepared[label] = at.line.into();
        match label {
            "sampling_boundary" => {
                attempt.prepared["build"] = native::build(&checkpoint["harness_build"]);
                attempt.prepared["runtime_identity"] = fields(
                    &checkpoint["runtime_identity"],
                    &[
                        "config_layers_v1",
                        "selected_model_v1",
                        "tool_manifest_v1",
                        "turn_settings_v1",
                    ],
                );
            }
            "pre_send" => {
                attempt.prepared["model"] = json!(id(&capture["model"]));
                attempt.prepared["has_sampling_boundary"] =
                    json!(capture["has_sampling_boundary"].as_bool());
            }
            _ => {
                report.captures.push(at.row(
                    json!({"turn":turn,"id":physical,"request":p["sampling_request_id"],
                    "state":"retained_body","transport":capture["transport"]}),
                ));
                for (text, hash) in [
                    ("transport_request_json", "transport_request_sha256"),
                    ("logical_request_json", "logical_request_sha256"),
                ] {
                    if text == "transport_request_json"
                        && capture["transport"] == "responses_http"
                        && capture[text].is_null()
                    {
                        report.coverage(at, "http_transport_body_not_retained", physical);
                        continue;
                    }
                    if let (Some(body), Some(expected)) =
                        (capture[text].as_str(), sha(&capture[hash]))
                        && digest(body) == expected
                    {
                        attempt.prepared[hash] = expected.into();
                    } else {
                        report.gap(at, "unverified_request_body", physical);
                    }
                }
            }
        }
    }

    pub(super) fn terminal(
        &mut self,
        at: At,
        thread: &str,
        turn: &str,
        t: &Value,
        report: &mut Report,
    ) {
        let Some(epoch) = t["startedAtUnixMs"].as_i64() else {
            report.gap(at, "missing_timing_origin", turn);
            return;
        };
        self.clock(at, turn, t, report);
        stages(at, thread, turn, epoch, t, report);
        let recovery = &t["recoveryTelemetry"];
        let rows = recovery["attempts"].as_array();
        if let (Some(domain), Some(owner)) = (
            id(&t["activityTimeline"]["clockDomainId"]),
            id(&recovery["clock_id"]),
        ) && domain != owner
        {
            report.gap(at, "attempt_clock_mismatch", turn);
            return;
        }
        if t["profileValid"] == false
            || t["modelRequestHistoryTruncated"] == true
            || recovery["scope_complete"] == false
            || recovery["counter_saturated"] == true
            || recovery["actual_request_count"]
                .as_u64()
                .is_some_and(|n| Some(n) != rows.map(|a| a.len() as u64))
        {
            report.gap(at, "incomplete_attempt_profile", turn);
        }
        let mut owners = BTreeMap::new();
        for request in t["modelRequests"].as_array().into_iter().flatten() {
            let logical = key(&request["samplingRequestId"]);
            let physical = request["physicalAttemptIds"].as_array();
            if physical.is_none_or(Vec::is_empty) && request["dispatchMs"].is_number() {
                report.gap(at, "dispatch_without_physical_id", logical);
            }
            for (index, value) in physical.into_iter().flatten().enumerate() {
                let pid = key(value);
                if !register_evidence(&mut owners, pid, (request, index)) {
                    report.gap(at, "duplicate_model_attempt", pid);
                }
            }
        }
        for row in rows.into_iter().flatten() {
            let physical = key(&row["attempt_id"]);
            let logical = key(&row["request_id"]);
            let Some(attempt) = self.attempt(at, turn, logical, physical, report) else {
                continue;
            };
            let Some(start) = offset(epoch, seconds(&row["start_time"])) else {
                report.gap(at, "missing_dispatch_timestamp", physical);
                continue;
            };
            let mut end = offset(epoch, seconds(&row["end_time"]));
            let outcome =
                id(&row["outcome"]).filter(|v| matches!(*v, "success" | "failed" | "cancelled"));
            if row["retention_status"] != "complete"
                || outcome.is_none()
                || end.is_some_and(|n| n < start)
            {
                end = None;
            }
            let mut data = json!({"start_ms":start,"end_ms":end,"outcome":outcome,"basis":"physical_transport",
                "retry":row["recovery_induced"].as_bool()});
            match owners.remove(physical) {
                Some(EvidenceSlot::Unique((request, index))) => {
                    if key(&request["samplingRequestId"]) != logical
                        || (index == 0 && offset(epoch, request["dispatchMs"].as_u64()) != Some(start))
                    {
                        report.gap(at, "dispatch_identity_mismatch", physical);
                        attempt.conflict = true;
                    }
                    data["wire_sha256"] = json!(sha(&request["requestSha256ByAttempt"][physical]));
                    data["generation"] = json!(request["generationIndex"].as_u64());
                    data["usage"] = fields(
                        &request["tokenUsageByAttempt"][physical],
                        &[
                            "inputTokens",
                            "cachedInputTokens",
                            "outputExcludingReportedReasoningTokens",
                            "reasoningTokens",
                            "totalTokens",
                        ],
                    );
                }
                // Independent transport timestamps remain usable; the shared
                // model request's usage and wire fields cannot be attributed.
                Some(EvidenceSlot::Ambiguous) => {}
                None => report.gap(at, "attempt_without_model_request", physical),
            }
            if attempt.dispatch.replace((at, data)).is_some() {
                report.gap(at, "duplicate_dispatch", physical);
                attempt.conflict = true;
            }
        }
        if rows.is_none() {
            report.gap(at, "missing_physical_timing", turn);
        }
        for (pid, slot) in owners {
            let EvidenceSlot::Unique((request, _)) = slot else {
                continue;
            };
            // A logical envelope cannot safely be assigned to one of many retries.
            let Some(start) = offset(epoch, request["dispatchMs"].as_u64()) else {
                continue;
            };
            if rows.is_some()
                || request["physicalAttemptIds"]
                    .as_array()
                    .is_none_or(|ids| ids.len() != 1)
            {
                report.gap(at, "missing_attempt_timing", pid);
                continue;
            }
            if let Some(attempt) =
                self.attempt(at, turn, key(&request["samplingRequestId"]), pid, report)
            {
                let end = offset(epoch, request["completedMs"].as_u64()).filter(|n| *n >= start);
                attempt.dispatch = Some((
                    at,
                    json!({"start_ms":start,"end_ms":end,
                    "basis":"single_attempt_logical_envelope"}),
                ));
            }
        }
    }

    pub(super) fn journal_end(
        &mut self,
        at: At,
        turn: &str,
        physical: &str,
        end: i64,
        outcome: String,
        report: &mut Report,
    ) {
        let attempt = self
            .attempts
            .entry((turn.to_owned(), physical.to_owned()))
            .or_default();
        if attempt.late_end.replace((at, end, outcome)).is_some() {
            report.gap(at, "duplicate_late_outcome", physical);
            attempt.conflict = true;
        }
    }

    pub(super) fn journal_dispatch(
        &mut self,
        loc: (At, At),
        turn: &str,
        logical: &str,
        physical: &str,
        start: i64,
        report: &mut Report,
    ) {
        let (anchor, at) = loc;
        let Some(attempt) = self.attempt(at, turn, logical, physical, report) else {
            return;
        };
        let (_, row) = attempt.dispatch.get_or_insert_with(|| {
            (
                anchor,
                json!({"start_ms":start,"end_ms":null,"basis":"journal_dispatch"}),
            )
        });
        if row["start_ms"] != start || !row["journal_dispatch"].is_null() {
            attempt.conflict = true;
            report.gap(at, "journal_dispatch_conflict", physical);
        } else {
            row["journal_dispatch"] = json!(at);
        }
    }

    pub(super) fn finish(self, thread: &str, report: &mut Report) {
        for ((turn, physical), attempt) in self.attempts {
            let mut info = json!({"thread":thread,"turn":turn,"id":physical,"sampling_request_id":attempt.logical});
            if !attempt.prepared.is_null() {
                info["preparation"] = attempt.prepared;
            }
            let Some((at, mut dispatch)) = attempt.dispatch else {
                if let Some(loc) = attempt.first_marker {
                    report.count("prepared_without_observed_dispatch");
                    report.markers.push(loc.row(info));
                }
                if let Some((loc, _, _)) = attempt.late_end {
                    report.gap(loc, "outcome_without_dispatch", &physical);
                }
                continue;
            };
            if let Some((loc, end, outcome)) = attempt.late_end {
                if !dispatch["end_ms"].is_null()
                    || dispatch["start_ms"].as_i64().is_none_or(|s| end < s)
                {
                    report.gap(loc, "conflicting_late_outcome", &physical);
                } else {
                    dispatch["end_ms"] = end.into();
                    dispatch["outcome"] = outcome.into();
                    dispatch["journal_outcome"] = json!(loc);
                }
            }
            if attempt.conflict || thread.is_empty() {
                report.gap(at, "ambiguous_dispatch", &physical);
                continue;
            }
            if dispatch["end_ms"].is_null() {
                report.gap(at, "unknown_attempt_end", &physical);
            }
            if let (Some(actual), Some(saved)) = (
                sha(&dispatch["wire_sha256"]),
                sha(&info["preparation"]["transport_request_sha256"]),
            ) && actual != saved
            {
                report.gap(at, "wire_hash_mismatch", &physical);
            }
            if let Value::Object(values) = dispatch {
                for (k, v) in values {
                    info[k] = v;
                }
            }
            report.requests.push(at.row(info));
        }
    }
}

fn stages(at: At, thread: &str, turn: &str, epoch: i64, t: &Value, report: &mut Report) {
    let blocking = &t["activityTimeline"]["blocking"];
    if blocking.is_null()
        || blocking["droppedIntervals"].as_u64().is_some_and(|n| n > 0)
        || blocking["droppedDependencies"]
            .as_u64()
            .is_some_and(|n| n > 0)
        || t["toolCallTimingOverflow"].as_u64().is_some_and(|n| n > 0)
    {
        report.coverage(at, "partial_stage_coverage", turn);
    }
    let mut cells = BTreeMap::new();
    let absolute_ns = |offset: Option<u64>| {
        epoch
            .checked_mul(1_000_000)?
            .checked_add(i64::try_from(offset?).ok()?)
    };
    let mut add = |stage: Stage,
                   execution: &str,
                   cell: Option<&str>,
                   wait: &Value,
                   start: Option<u64>,
                   end: Option<u64>| {
        match (absolute_ns(start), absolute_ns(end)) {
            (Some(a), Some(b)) if a <= b && !execution.is_empty() => {
                report
                    .stages
                    .push(at.row(json!({"thread":thread,"turn":turn,"id":execution,
                    "cell":cell,"stage":stage,"prerequisite":id(&wait["prerequisite"]),
                    "wait_id":wait["id"].as_u64(),"cancelled":wait["cancelled"].as_bool(),
                    "start_ms":a/1_000_000,"end_ms":b/1_000_000,"start_ns":a,"end_ns":b})));
            }
            _ => report.coverage(at, "invalid_or_censored_stage", execution),
        }
    };
    for tool in t["toolCalls"].as_array().into_iter().flatten() {
        let execution = key(&tool["executionId"]);
        let cell = id(&tool["parentCellId"]);
        cells.insert(execution, cell);
        if let Some(admitted) = tool["parallelGateAdmittedAtMs"].as_u64() {
            let poll = tool["firstPollAtMs"]
                .as_u64()
                .and_then(|n| n.checked_mul(1_000_000));
            add(
                Stage::GateAdmission,
                execution,
                cell,
                &Value::Null,
                poll,
                admitted.checked_mul(1_000_000),
            );
        }
    }
    for wait in blocking["intervals"].as_array().into_iter().flatten() {
        let execution = key(&wait["dependent"]);
        let cell = cells.get(execution).copied().flatten();
        let start = wait["startNs"].as_u64();
        let end = wait["endNs"].as_u64();
        // A pending sampling-admission acquisition is both resource contention
        // and an observed sampling suspension, not two additive durations.
        if wait["category"] == "resource_contention" {
            add(Stage::ResourceContention, execution, cell, wait, start, end);
        }
        if execution == "sampling" {
            add(Stage::SamplingBlock, execution, cell, wait, start, end);
        }
    }
}
