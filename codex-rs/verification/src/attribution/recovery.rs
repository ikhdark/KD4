//! Temporal associations, not counterfactual retry or model costs.
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde_json::Value;
use serde_json::json;

use super::Event;
use super::Scope;
use super::intervals::Tick;
use super::intervals::ms;
use super::intervals::summary;
use super::label;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Failed,
    Success,
    ExpectedNegative,
    Interrupted,
    Unknown,
}

fn outcome(event: Event<'_>) -> Outcome {
    let row = event.row;
    let status = row["outcome"].as_str();
    let failure = label(&row["failure"]);
    match status {
        _ if matches!(failure, Some("interrupted" | "declined" | "shutdown")) => {
            Outcome::Interrupted
        }
        Some("cancelled" | "interrupted" | "declined") => Outcome::Interrupted,
        Some("search_no_match" | "differences_found" | "format_differences")
            if row["failure"].is_null() =>
        {
            Outcome::ExpectedNegative
        }
        _ if failure.is_some() || row["exit_code"].as_i64().is_some_and(|code| code != 0) => {
            Outcome::Failed
        }
        Some("failed" | "failure" | "error" | "partial_paths") => Outcome::Failed,
        Some("success" | "completed") => Outcome::Success,
        _ if row["exit_code"] == 0 => Outcome::Success,
        // A matched Claude terminal requires an explicit is_error boolean.
        // Success there need not carry an operating-system exit code.
        None if row["emitted_line"].is_u64() && row.get("failure") == Some(&Value::Null) => {
            Outcome::Success
        }
        _ => Outcome::Unknown,
    }
}

// Do not normalize quoting, paths or argument order to manufacture a retry.
// The tuple is private; even diagnostic labels from input stay out of the report.
type Invocation<'a> = (&'a str, &'a str, Vec<&'a str>);

fn invocation(row: &Value) -> Option<Invocation<'_>> {
    Some((
        label(&row["cwd"])?,
        label(&row["program"])?,
        row["args"]
            .as_array()?
            .iter()
            .map(Value::as_str)
            .collect::<Option<_>>()?,
    ))
}

type Sequence<'a> = Vec<(Tick, Event<'a>)>;

fn subsequent<'a>(events: Option<&Sequence<'a>>, origin: Event<'a>) -> (Option<Event<'a>>, bool) {
    let (Some(events), Some((_, after))) = (events, origin.span()) else {
        return (None, false);
    };
    // Equal timestamps cannot prove order at the recorded resolution. Likewise
    // two starts at the same next instant do not identify a unique successor.
    let mut i = events.partition_point(|&(start, _)| start < after);
    if events
        .get(i)
        .is_some_and(|(_, e)| e.lane == origin.lane && e.index == origin.index)
    {
        i += 1;
    }
    let Some(&(start, e)) = events.get(i) else {
        return (None, false);
    };
    if start == after || events.get(i + 1).is_some_and(|next| next.0 == start) {
        return (None, true);
    }
    (Some(e), false)
}

// Anchor each group to its first command row. Links carry membership so one
// common failure does not create an unbounded sub-array in a paged projection.
fn rank<K: Ord>(groups: BTreeMap<K, Vec<Event<'_>>>) -> (Vec<Value>, BTreeMap<usize, usize>) {
    let mut groups: Vec<_> = groups.into_values().collect();
    groups.sort_by_key(|g| (Reverse(g.len()), g[0].index));
    let mut anchors = BTreeMap::new();
    let mut ranks = Vec::new();
    for events in groups {
        let first = events[0].index;
        anchors.extend(events.iter().map(|e| (e.index, first)));
        ranks.push(json!({
            "first_command_index": first,
            "failures": events.len(),
            "timing": summary(events.into_iter()),
        }));
    }
    (ranks, anchors)
}

pub(super) fn analyze<'a>(commands: &[Event<'a>], requests: &[Event<'a>]) -> Value {
    let mut attempts = BTreeMap::<Scope<'a>, Sequence<'a>>::new();
    let mut reruns = BTreeMap::<_, Sequence<'a>>::new();
    let mut successes = BTreeMap::<_, Sequence<'a>>::new();
    let mut diagnostics = BTreeMap::<_, Vec<_>>::new();
    let mut invocations = BTreeMap::<_, Vec<_>>::new();
    let mut signatures = BTreeMap::<_, Vec<_>>::new();
    let mut failed = Vec::new();
    let (mut ok, mut interrupted, mut negative, mut unknown) = (0, 0, 0, 0);
    for &e in requests {
        if let Some(start) = e.start
            && e.end.is_none_or(|end| end >= start)
        {
            attempts.entry(e.scope).or_default().push((start, e));
        }
    }
    for &e in commands {
        match outcome(e) {
            Outcome::Success => ok += 1,
            Outcome::ExpectedNegative => negative += 1,
            Outcome::Interrupted => interrupted += 1,
            Outcome::Unknown => unknown += 1,
            Outcome::Failed => {
                failed.push(e);
                if let Some(key) = invocation(e.row) {
                    reruns.entry((e.scope, key.clone())).or_default();
                    invocations.entry(key).or_default().push(e);
                }
                if let Some(tag) = label(&e.row["failure"]) {
                    diagnostics.entry(tag).or_default().push(e);
                }
                if let Some(hash) = label(&e.row["stderr_sha256"])
                    && hash.len() == 64
                    && hash.bytes().all(|b| b.is_ascii_hexdigit())
                    && !hash.eq_ignore_ascii_case(
                        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                    )
                {
                    signatures
                        .entry(hash.to_ascii_lowercase())
                        .or_default()
                        .push(e);
                }
            }
        }
    }
    // Index subsequent work only for invocations with a recorded failure.
    if !reruns.is_empty() {
        for &e in commands {
            let (Some((start, _)), Some(key)) = (e.span(), invocation(e.row)) else {
                continue;
            };
            let group = (e.scope, key);
            if let Some(series) = reruns.get_mut(&group) {
                series.push((start, e));
                if outcome(e) == Outcome::Success {
                    successes.entry(group).or_default().push((start, e));
                }
            }
        }
    }
    for sequence in attempts
        .values_mut()
        .chain(reruns.values_mut())
        .chain(successes.values_mut())
    {
        sequence.sort_unstable_by_key(|(start, e)| (*start, e.index));
    }

    let (invocation_ranks, invocation_group) = rank(invocations);
    let (tag_ranks, tag_group) = rank(diagnostics);
    let (signature_ranks, signature_group) = rank(signatures);
    let mut linked = BTreeMap::new();
    let mut observed_successes = BTreeSet::new();
    let (mut repeated, mut recovered, mut associated, mut missing_key) = (0, 0, 0, 0);
    let mut details = Vec::new();
    for &event in &failed {
        let key = invocation(event.row).map(|invocation| (event.scope, invocation));
        if key.is_none() {
            missing_key += 1;
        }
        let (next, tied_rerun) = subsequent(key.as_ref().and_then(|k| reruns.get(k)), event);
        let (success, tied_success) =
            subsequent(key.as_ref().and_then(|k| successes.get(k)), event);
        let (attempt, tied_request) = subsequent(attempts.get(&event.scope), event);
        let next_failed = match next.map(outcome) {
            Some(Outcome::Failed) => Some(true),
            Some(Outcome::Success | Outcome::ExpectedNegative) => Some(false),
            _ => None,
        };
        if next_failed == Some(true) {
            repeated += 1;
        }
        if let Some(success) = success {
            recovered += 1;
            observed_successes.insert(success.index);
        }
        if let Some(attempt) = attempt {
            associated += 1;
            linked.insert(attempt.index, attempt);
        }
        let elapsed =
            |endpoint: Option<Tick>| Some(ms(u128::from(endpoint?.checked_sub(event.end?)?)));
        details.push(json!({
            "command_index": event.index,
            "source": event.scope.0,
            "line": event.row["line"].as_u64(),
            "next_same_invocation_index": next.map(|e| e.index),
            "next_same_invocation_failed": next_failed,
            "invocation_group": invocation_group.get(&event.index),
            "failure_tag_group": tag_group.get(&event.index),
            "stderr_digest_group": signature_group.get(&event.index),
            "first_later_success_index": success.map(|e| e.index),
            "elapsed_to_success_end_ms": elapsed(success.and_then(|e| e.end)),
            "next_request_index": attempt.map(|e| e.index),
            "next_request_retry": attempt.and_then(|e| e.row["retry"].as_bool()),
            "gap_to_request_start_ms": elapsed(attempt.and_then(|e| e.start)),
            "ambiguous_start": {"rerun": tied_rerun, "success": tied_success, "request": tied_request},
        }));
    }
    json!({
        "basis": "First strictly later observed start in the same source/thread/turn. Exact cwd/program/argv for reruns. No proof of causation, model visibility, or avoidable cost.",
        "known_terminal_outcomes": commands.len() - unknown,
        "failed": failed.len(),
        "successful": ok,
        "expected_negative": negative,
        "interrupted_declined_or_shutdown": interrupted,
        "unknown_outcome": unknown,
        "timing": summary(failed.iter().copied()),
        "next_same_invocation_failed": repeated,
        "with_observed_later_success": recovered,
        "distinct_later_successes": observed_successes.len(),
        "without_established_recovery": failed.len() - recovered,
        "missing_invocation_identity": missing_key,
        "with_subsequent_request": associated,
        "without_established_subsequent_request": failed.len() - associated,
        "distinct_subsequent_requests": linked.len(),
        "subsequent_request_timing": summary(linked.into_values()),
        "links": details,
        "isolation_order": "Descending observed failures. Separate, overlapping rankings, not independent causes.",
        "by_exact_invocation": invocation_ranks,
        "by_failure_tag": tag_ranks,
        "by_nonempty_stderr_digest": signature_ranks,
    })
}
