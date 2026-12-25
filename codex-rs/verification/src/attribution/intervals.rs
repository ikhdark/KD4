//! Half-open spans in one recorded time domain. A global wall union is not
//! additive across workers; causal comparisons are confined to one turn.
use std::cmp::Reverse;
use std::collections::BTreeMap;

use serde_json::Value;
use serde_json::json;

use super::Event;
use super::Lane;
use super::Scope;
use super::label;

pub(super) type Tick = u64;
pub(super) type Span = (Tick, Tick);
const NS_PER_MS: Tick = 1_000_000;

pub(super) fn timestamp(value: &Value, exact: &Value) -> Option<Tick> {
    let n = value.as_f64().filter(|n| n.is_finite() && *n >= 0.0)?;
    // A positive resource suspension can fit inside one coarse millisecond.
    // Accept its precise endpoint only in the same absolute clock domain.
    if !exact.is_null() {
        return exact.as_u64().filter(|t| t / NS_PER_MS == n as Tick);
    }
    // Scale only the fractional part in floating point, including for Unix ms.
    (n as Tick)
        .checked_mul(NS_PER_MS)?
        .checked_add((n.fract() * NS_PER_MS as f64).round() as Tick)
}

pub(super) fn ms(ns: u128) -> f64 {
    ns as f64 / NS_PER_MS as f64
}

fn length(spans: &[Span]) -> u128 {
    spans.iter().map(|(a, b)| u128::from(b - a)).sum()
}

fn merge(spans: &mut Vec<Span>) {
    spans.sort_unstable();
    let mut n = 0;
    for i in 0..spans.len() {
        let (a, b) = spans[i];
        if n > 0 && a <= spans[n - 1].1 {
            spans[n - 1].1 = spans[n - 1].1.max(b);
        } else {
            spans[n] = (a, b);
            n += 1;
        }
    }
    spans.truncate(n);
}

// Input masks are already disjoint and sorted. Emit only covered (or only
// uncovered) pieces, never a sum of pairwise overlaps with individual holders.
fn pieces((a, b): Span, masks: &[Span], covered: bool, out: &mut Vec<Span>) {
    let mut cursor = a;
    for &(start, end) in &masks[masks.partition_point(|&(_, end)| end <= a)..] {
        if start >= b {
            break;
        }
        let segment = if covered {
            (a.max(start), b.min(end))
        } else {
            (cursor, start)
        };
        if segment.0 < segment.1 {
            out.push(segment);
        }
        cursor = end;
    }
    if !covered && cursor < b {
        out.push((cursor, b));
    }
}

#[derive(Default)]
struct Timeline<'a> {
    count: usize,
    accumulated: u128,
    turns: BTreeMap<Scope<'a>, Vec<Span>>,
}

impl<'a> Timeline<'a> {
    fn add(&mut self, scope: Scope<'a>, span: Span) {
        self.count += 1;
        self.accumulated += u128::from(span.1 - span.0);
        self.turns.entry(scope).or_default().push(span);
    }

    fn finish(&mut self) {
        for spans in self.turns.values_mut() {
            merge(spans);
        }
    }

    fn new(events: impl Iterator<Item = Event<'a>>) -> Self {
        let mut t = Self::default();
        for event in events {
            if let Some(span) = event.span() {
                t.add(event.scope, span);
            }
        }
        t.finish();
        t
    }

    fn union_by_turn(&self) -> Option<u128> {
        (!self.turns.is_empty()).then(|| self.turns.values().map(|s| length(s)).sum())
    }

    fn summary(&self) -> Value {
        let mut wall: Vec<_> = self.turns.values().flatten().copied().collect();
        merge(&mut wall);
        json!({
            "intervals": self.count,
            "turns": self.turns.len(),
            "accumulated_ms": (self.count != 0).then(|| ms(self.accumulated)),
            "union_ms": (self.count != 0).then(|| ms(length(&wall))),
            "sum_turn_unions_ms": self.union_by_turn().map(ms),
        })
    }

    // Never subtract the full duration of a missing counterpart as if it had
    // been observed idle. Show the denominator of every paired comparison.
    fn compare(&self, other: &Self) -> (Option<u128>, Value) {
        let mut paired = 0;
        let mut left = 0_u128;
        let mut right = 0_u128;
        let mut intersections = Vec::new();
        for (scope, spans) in &self.turns {
            if let Some(masks) = other.turns.get(scope) {
                paired += 1;
                left += length(spans);
                right += length(masks);
                for &span in spans {
                    pieces(span, masks, true, &mut intersections);
                }
            }
        }
        let overlap = (paired > 0).then(|| length(&intersections));
        let value = json!({
            "paired_turns": paired,
            "left_unpaired_turns": self.turns.len() - paired,
            "right_unpaired_turns": other.turns.len() - paired,
            "overlap_ms": overlap.map(ms),
            "left_only_ms": overlap.map(|n| ms(left - n)),
            "right_only_ms": overlap.map(|n| ms(right - n)),
        });
        (overlap, value)
    }
}

pub(super) fn summary<'a>(events: impl Iterator<Item = Event<'a>>) -> Value {
    Timeline::new(events).summary()
}

// Do not present a Claude API-to-last-block bound or a logical KD4 fallback as
// a measured physical transport duration. Keep dispatch-only attempts visible.
fn request_evidence(requests: &[Event<'_>]) -> Value {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for &event in requests {
        let basis = match event.row["basis"].as_str() {
            Some("physical_transport") => "transport",
            Some("single_attempt_logical_envelope") => "logical_envelope",
            Some("api_request_to_last_assistant_block") => "assistant_response_bound",
            Some("journal_dispatch") => "dispatch_only",
            _ => "unclassified",
        };
        groups.entry(basis).or_default().push(event);
    }
    let mut evidence = json!({});
    for (basis, group) in groups {
        evidence[basis] = json!({
            "observations": group.len(),
            "timing": summary(group.into_iter()),
        });
    }
    evidence
}

// An execution can have both command and explicit gate-held observations.
// Count it once and let it see only *other* executions as siblings.
#[derive(Default)]
struct Cell<'a> {
    occupied: Vec<Span>,
    alone: BTreeMap<&'a str, Vec<Span>>,
}

impl<'a> Cell<'a> {
    fn new(mut edges: Vec<(Tick, bool, &'a str)>) -> Self {
        let mut cell = Self::default();
        let mut active = BTreeMap::<_, usize>::new();
        let mut last = 0;
        edges.sort_unstable();
        for (at, enter, id) in edges {
            if last < at && !active.is_empty() {
                cell.occupied.push((last, at));
                if active.len() == 1
                    && let Some((&only, _)) = active.first_key_value()
                {
                    cell.alone.entry(only).or_default().push((last, at));
                }
            }
            if enter {
                *active.entry(id).or_default() += 1;
            } else if let Some(count) = active.get_mut(id) {
                *count -= 1;
                if *count == 0 {
                    active.remove(id);
                }
            }
            last = at;
        }
        merge(&mut cell.occupied);
        cell
    }

    fn uncovered(&self, id: &str, span: Span) -> Vec<Span> {
        let mut out = Vec::new();
        pieces(span, &self.occupied, false, &mut out);
        if let Some(solo) = self.alone.get(id) {
            pieces(span, solo, true, &mut out);
        }
        out
    }
}

type CellId<'a> = (Scope<'a>, &'a str);

pub(super) fn analyze<'a>(
    commands: &[Event<'a>],
    requests: &[Event<'a>],
    stages: &[Event<'a>],
) -> Value {
    let owners: BTreeMap<_, _> = commands
        .iter()
        .filter_map(|e| Some((e.identity(), label(&e.row["cell"])?)))
        .collect();
    let cell_id = |e: Event<'a>| -> Option<CellId<'a>> {
        let from_command = owners.get(&e.identity()).copied();
        let reported = label(&e.row["cell"]);
        if reported.is_some() && from_command.is_some() && reported != from_command {
            return None;
        }
        Some((e.scope, reported.or(from_command)?))
    };
    let mut edges = BTreeMap::<_, Vec<_>>::new();
    for &event in commands
        .iter()
        .chain(stages.iter().filter(|e| e.lane == Lane::GateHeld))
    {
        if let (Some(key), Some((a, b))) = (cell_id(event), event.span()) {
            let group = edges.entry(key).or_default();
            if a < b {
                group.extend([(a, true, event.id), (b, false, event.id)]);
            }
        }
    }
    let cells: BTreeMap<_, _> = edges.into_iter().map(|(k, v)| (k, Cell::new(v))).collect();
    let tools = Timeline::new(commands.iter().copied());
    let model = Timeline::new(requests.iter().copied());
    let stage = |lane| stages.iter().copied().filter(move |e| e.lane == lane);
    let blocked = Timeline::new(stage(Lane::SamplingBlock));

    let exposure = |events: &[Event<'a>]| {
        let mut exposed = Timeline::default();
        let mut measured = 0;
        let mut total = 0;
        for &e in events {
            let (Some(cell), Some(span)) = (cell_id(e).and_then(|k| cells.get(&k)), e.span())
            else {
                continue;
            };
            measured += 1;
            total += u128::from(span.1 - span.0);
            // Retain fully covered turns as observed zero, distinct from no evidence.
            exposed.turns.entry(e.scope).or_default();
            for part in cell.uncovered(e.id, span) {
                exposed.add(e.scope, part);
            }
        }
        exposed.finish();
        let (overlap, block_comparison) = exposed.compare(&blocked);
        let uncovered = exposed.union_by_turn();
        let value = json!({
            "measured": measured,
            "unpositioned_or_missing_cell_observations": events.len() - measured,
            "sibling_covered_ms": (measured != 0).then(|| ms(total - exposed.accumulated)),
            "sibling_uncovered_ms": (measured != 0).then(|| ms(exposed.accumulated)),
            "exposed_sum_turn_unions_ms": uncovered.map(ms),
            "exposed_vs_sampling_block": block_comparison,
            "exposed_vs_model": exposed.compare(&model).1,
        });
        ((overlap, uncovered), value)
    };

    let mut candidates = BTreeMap::<_, Vec<_>>::new();
    for &event in commands {
        candidates
            .entry((event.lane, label(&event.row["program"])))
            .or_default()
            .push(event);
    }
    for event in stage(Lane::ResourceContention) {
        candidates
            .entry((event.lane, label(&event.row["prerequisite"])))
            .or_default()
            .push(event);
    }
    let mut isolations = Vec::new();
    for ((lane, key), group) in candidates {
        let command = lane == Lane::Command;
        let (rank, detail) = exposure(&group);
        let timing = Timeline::new(group.iter().copied());
        isolations.push((
            Reverse((rank, timing.accumulated)),
            json!({
                "first_command_index": command.then_some(group[0].index),
                "first_stage_index": (!command).then_some(group[0].index),
                "has_group_identity": key.is_some(),
                "rows": group.len(),
                "timing": timing.summary(),
                "exposure": detail,
            }),
        ));
    }
    isolations.sort_by_key(|(key, _)| *key);
    let ranked: Vec<_> = isolations.into_iter().map(|(_, row)| row).collect();
    let admission: Vec<_> = stage(Lane::GateAdmission).collect();
    let waits: Vec<_> = stage(Lane::ResourceContention).collect();
    json!({
        "basis": "Observed endpoint resolution only; command and admission boundaries can be coarse. Uncovered time and sampling overlaps are not causal savings. Admission is not contention.",
        "sibling_basis": "Other recorded commands or explicit gate holders in the same source/thread/turn/cell; not proof of lock incompatibility.",
        "comparison_basis": "On paired turns, commands_vs_model.left_only_ms is command time outside observed model attempts. sampling_block_vs_commands.left_only_ms is sampling wait not accounted for by command occupancy.",
        "commands": tools.summary(),
        "model_attempts": model.summary(),
        "model_intervals_by_basis": request_evidence(requests),
        "sampling_block": blocked.summary(),
        "commands_vs_model": tools.compare(&model).1,
        "sampling_block_vs_commands": blocked.compare(&tools).1,
        "command_exposure": exposure(commands).1,
        "gate_admission": summary(admission.iter().copied()),
        "gate_exposure": exposure(&admission).1,
        "gate_held": summary(stage(Lane::GateHeld)),
        "resource_contention": summary(waits.iter().copied()),
        "resource_exposure": exposure(&waits).1,
        "isolation_order": "Overlapping candidate groups by exact program or contention prerequisite. Observed sampling overlap of exposed time, exposed turn union, then accumulated time; missing evidence last.",
        "next_isolations": ranked,
    })
}
