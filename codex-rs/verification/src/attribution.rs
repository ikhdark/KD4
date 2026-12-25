//! Offline, observed-time accounting. Output references are zero-based indices into
//! the normalized population, never strings copied from a command or its output.
mod intervals;
mod recovery;

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde_json::Value;
use serde_json::json;

use intervals::Span;
use intervals::Tick;
use intervals::timestamp;

type Turn<'a> = (&'a str, &'a str);
type Scope<'a> = (Option<u64>, Turn<'a>);
type Identity<'a> = (Scope<'a>, &'a str);

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Lane {
    Command,
    Request,
    GateAdmission,
    GateHeld,
    ResourceContention,
    SamplingBlock,
}

#[derive(Clone, Copy)]
struct Event<'a> {
    row: &'a Value,
    index: usize,
    scope: Scope<'a>,
    id: &'a str,
    lane: Lane,
    start: Option<Tick>,
    end: Option<Tick>,
}

impl<'a> Event<'a> {
    fn identity(self) -> Identity<'a> {
        (self.scope, self.id)
    }

    fn span(self) -> Option<Span> {
        let start = self.start?;
        let end = self.end?;
        (start <= end).then_some((start, end))
    }
}

fn label(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.trim().is_empty())
}

fn turn(row: &Value) -> Option<Turn<'_>> {
    Some((label(&row["thread"])?, label(&row["turn"])?))
}

fn rows<'a>(population: &'a Value, field: &str) -> &'a [Value] {
    population[field].as_array().map_or(&[], Vec::as_slice)
}

fn collect<'a>(
    rows: &'a [Value],
    kind: Option<Lane>,
    sources: &BTreeMap<Turn<'a>, BTreeSet<u64>>,
) -> (Vec<Event<'a>>, Value) {
    let mut seen = BTreeSet::new();
    let mut duplicate = BTreeSet::new();
    let mut invalid_identity = 0;
    let mut unknown_stage = 0;
    let mut events = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let (Some(turn), Some(id)) = (turn(row), label(&row["id"])) else {
            invalid_identity += 1;
            continue;
        };
        // Legacy attempt/stage rows need not carry the file index. Never guess
        // between two recordings of the same turn.
        let source = match row["source"].as_u64() {
            Some(source) => Some(source),
            None if row["source"].is_null() && sources.get(&turn).is_none_or(|s| s.len() == 1) => {
                sources.get(&turn).and_then(|s| s.first().copied())
            }
            None => {
                invalid_identity += 1;
                continue;
            }
        };
        let lane = match kind {
            Some(lane) => lane,
            None => match row["stage"].as_str() {
                Some("gate_admission") => Lane::GateAdmission,
                Some("gate_held") => Lane::GateHeld,
                Some("resource_contention") => Lane::ResourceContention,
                Some("sampling_block") => Lane::SamplingBlock,
                _ => {
                    unknown_stage += 1;
                    continue;
                }
            },
        };
        let event = Event {
            row,
            index,
            scope: (source, turn),
            id,
            lane,
            start: timestamp(&row["start_ms"], &row["start_ns"]),
            end: timestamp(&row["end_ms"], &row["end_ns"]),
        };
        // A tool/attempt has one terminal identity, but can wait many times.
        if kind.is_some() && !seen.insert(event.identity()) {
            duplicate.insert(event.identity());
        }
        events.push(event);
    }

    let before = events.len();
    events.retain(|event| !duplicate.contains(&event.identity()));
    let duplicate_rows = before - events.len();
    let unique = events.len();
    events.retain(|event| event.lane != Lane::Command || event.row["complete"] == true);
    let coverage = json!({
        "rows": rows.len(),
        "invalid_or_ambiguous_identity": invalid_identity,
        "duplicate_rows_excluded": duplicate_rows,
        "unknown_stage": unknown_stage,
        "incomplete_commands_excluded": unique - events.len(),
        "retained": events.len(),
        "missing_or_invalid_interval": events.iter().filter(|e| e.span().is_none()).count(),
    });
    (events, coverage)
}

/// Analyze normalized, physically dispatched attempts, terminal commands and
/// positioned stages. No inference of dispatch from pre-send markers or elapsed gaps.
pub fn analyze(population: &Value) -> Value {
    let mut sources = BTreeMap::<_, BTreeSet<_>>::new();
    for field in ["commands", "requests", "stages"] {
        for row in rows(population, field) {
            if let (Some(turn), Some(source)) = (turn(row), row["source"].as_u64()) {
                sources.entry(turn).or_default().insert(source);
            }
        }
    }
    let (commands, command_coverage) =
        collect(rows(population, "commands"), Some(Lane::Command), &sources);
    let (requests, request_coverage) =
        collect(rows(population, "requests"), Some(Lane::Request), &sources);
    let (stages, stage_coverage) = collect(rows(population, "stages"), None, &sources);
    let absent: Vec<_> = ["commands", "requests", "stages"]
        .into_iter()
        .filter(|field| !population[*field].is_array())
        .collect();

    json!({
        "coverage": {
            "missing_arrays": absent,
            "upstream_gap_count": population["gaps"].as_array().map(Vec::len),
            "commands": command_coverage,
            "requests": request_coverage,
            "stages": stage_coverage,
        },
        "performance": intervals::analyze(&commands, &requests, &stages),
        "failures": recovery::analyze(&commands, &requests),
    })
}
